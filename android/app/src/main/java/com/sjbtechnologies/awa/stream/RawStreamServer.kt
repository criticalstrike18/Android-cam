package com.sjbtechnologies.awa.stream

import android.util.Log
import java.io.OutputStream
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.ArrayDeque
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/**
 * Low-latency raw framed TCP video server (`awa-raw-v1`, default port 8555).
 *
 * Wire format (all multi-byte integers big-endian):
 *
 * Session header (12 bytes, sent immediately on accept):
 *   [0..4]  ASCII "AWAV"
 *   [4]     version = 1
 *   [5]     codec (0 = H.264, 1 = H.265)
 *   [6]     rotation (0 = 0°, 1 = 90°, 2 = 180°, 3 = 270°)
 *   [7]     flags (0 reserved)
 *   [8..10] width  (u16 BE)
 *   [10..12] height (u16 BE)
 *
 * Per-frame header (16 bytes) + payload (size bytes of Annex-B NALUs):
 *   [0..8]  pts_us   (u64 BE, MediaCodec presentationTimeUs)
 *   [8]     flags    (u8: bit0=CONFIG, bit1=KEYFRAME, bit2=ROTATION_CHANGED)
 *   [9]     rotation (u8: 0..3)
 *   [10..12] reserved (u16 BE = 0)
 *   [12..16] size    (u32 BE)
 *
 * Backpressure: each client gets its own writer thread with a tiny bounded queue
 * (2 non-config frames). Slow clients drop stale delta frames and wait for the next
 * keyframe, triggering an IDR request — the MediaCodec drain thread never blocks and
 * latency cannot accumulate over long sessions.
 */
class RawStreamServer(
    private val port: Int = DEFAULT_PORT,
    private val onClientConnected: () -> Unit = {},
    private val onClientDisconnected: () -> Unit = {},
    private val onKeyframeNeeded: () -> Unit = {}
) {
    companion object {
        const val DEFAULT_PORT = 8555
        const val PROTOCOL_VERSION: Byte = 1
        const val CODEC_H264: Byte = 0
        const val CODEC_H265: Byte = 1

        const val FLAG_CONFIG: Byte = 0x01
        const val FLAG_KEYFRAME: Byte = 0x02
        const val FLAG_ROTATION_CHANGED: Byte = 0x04

        private const val MAX_QUEUED_FRAMES = 3
        private const val MAX_CLIENTS = 8
        private const val SEND_BUFFER_BYTES = 1024 * 1024
        private val MAGIC = byteArrayOf('A'.code.toByte(), 'W'.code.toByte(), 'A'.code.toByte(), 'V'.code.toByte())
    }

    data class FramePacket(
        val ptsUs: Long,
        val flags: Byte,
        val rotationCode: Byte,
        val data: ByteArray
    )

    @Volatile private var serverSocket: ServerSocket? = null
    private val running = AtomicBoolean(false)
    private var acceptThread: Thread? = null

    @Volatile private var streamCodec: Byte = CODEC_H264
    @Volatile private var streamWidth: Int = 1280
    @Volatile private var streamHeight: Int = 720
    @Volatile private var streamRotationCode: Byte = 0
    @Volatile private var cachedConfig: ByteArray? = null

    private val clients = CopyOnWriteArrayList<ClientSession>()
    val clientCount = AtomicInteger(0)
    val droppedFrames = AtomicLong(0)

    val isRunning: Boolean
        get() = running.get()

    fun updateStreamInfo(codec: Byte, width: Int, height: Int, rotationCode: Byte) {
        val geometryChanged = (streamCodec != codec || streamWidth != width || streamHeight != height)
        streamCodec = codec
        streamWidth = width
        streamHeight = height
        streamRotationCode = rotationCode
        if (geometryChanged) {
            cachedConfig = null
            // Close existing clients so they reconnect cleanly and parse the new AWAV header.
            disconnectAllClients()
        }
    }

    fun updateRotation(rotationCode: Byte) {
        streamRotationCode = rotationCode
    }

    fun clearConfig() {
        cachedConfig = null
    }

    fun start() {
        if (!running.compareAndSet(false, true)) return
        acceptThread = Thread({
            try {
                val ss = ServerSocket()
                ss.reuseAddress = true
                ss.bind(InetSocketAddress(port))
                serverSocket = ss
                Log.i("AWA-RAW", "RawStreamServer listening on port $port")

                while (running.get()) {
                    val socket = try {
                        ss.accept()
                    } catch (e: Exception) {
                        if (running.get()) Log.w("AWA-RAW", "accept error: ${e.message}")
                        break
                    }
                    setupClient(socket)
                }
            } catch (e: Exception) {
                if (running.get()) Log.e("AWA-RAW", "Server failed on port $port", e)
            } finally {
                running.set(false)
                disconnectAllClients()
                try {
                    serverSocket?.close()
                } catch (_: Exception) {
                }
                serverSocket = null
                Log.i("AWA-RAW", "RawStreamServer stopped")
            }
        }, "AWA-RawAccept").apply {
            isDaemon = true
            start()
        }
    }

    fun stop() {
        running.set(false)
        try {
            serverSocket?.close()
        } catch (_: Exception) {
        }
        serverSocket = null
        disconnectAllClients()
        acceptThread = null
    }

    fun disconnectAllClients() {
        val snapshot = clients.toList()
        clients.clear()
        clientCount.set(0)
        for (c in snapshot) {
            c.close()
        }
    }

    fun broadcastConfig(configBytes: ByteArray, ptsUs: Long) {
        cachedConfig = configBytes.copyOf()
        val pkt = FramePacket(
            ptsUs = ptsUs,
            flags = FLAG_CONFIG,
            rotationCode = streamRotationCode,
            data = cachedConfig!!
        )
        for (c in clients) {
            c.enqueue(pkt, isConfig = true)
        }
    }

    fun broadcastFrame(frameBytes: ByteArray, ptsUs: Long, isKeyframe: Boolean, rotationChanged: Boolean) {
        var flags: Int = 0
        if (isKeyframe) flags = flags or FLAG_KEYFRAME.toInt()
        if (rotationChanged) flags = flags or FLAG_ROTATION_CHANGED.toInt()

        val pkt = FramePacket(
            ptsUs = ptsUs,
            flags = flags.toByte(),
            rotationCode = streamRotationCode,
            data = frameBytes
        )
        for (c in clients) {
            c.enqueue(pkt, isConfig = false)
        }
    }

    private fun setupClient(socket: Socket) {
        if (clientCount.get() >= MAX_CLIENTS) {
            Log.w("AWA-RAW", "Rejecting client (${socket.remoteSocketAddress}): max $MAX_CLIENTS reached")
            try {
                socket.close()
            } catch (_: Exception) {
            }
            return
        }
        try {
            socket.tcpNoDelay = true
            socket.sendBufferSize = SEND_BUFFER_BYTES
        } catch (_: Exception) {
        }
        val session = ClientSession(
            socket = socket,
            codec = streamCodec,
            width = streamWidth,
            height = streamHeight,
            rotationCode = streamRotationCode,
            initialConfig = cachedConfig
        )
        clients.add(session)
        val count = clientCount.incrementAndGet()
        Log.i("AWA-RAW", "Client connected (${socket.remoteSocketAddress}), active=$count")
        session.start()
        onClientConnected()
        onKeyframeNeeded()
    }

    private inner class ClientSession(
        private val socket: Socket,
        private val codec: Byte,
        private val width: Int,
        private val height: Int,
        private val rotationCode: Byte,
        private val initialConfig: ByteArray?
    ) {
        private val alive = AtomicBoolean(true)
        private val lock = Object()
        private val queue = ArrayDeque<FramePacket>(4)
        private val hdrBuf = ByteArray(16)
        private var awaitingKeyframe = initialConfig != null
        private var lastDropRequestNs = 0L

        fun start() {
            Thread({
                var out: OutputStream? = null
                try {
                    out = socket.getOutputStream()
                    // 12-byte session header written in a single syscall.
                    val sessionHdr = ByteArray(12)
                    System.arraycopy(MAGIC, 0, sessionHdr, 0, 4)
                    sessionHdr[4] = PROTOCOL_VERSION
                    sessionHdr[5] = codec
                    sessionHdr[6] = rotationCode
                    sessionHdr[7] = 0
                    sessionHdr[8] = ((width ushr 8) and 0xFF).toByte()
                    sessionHdr[9] = (width and 0xFF).toByte()
                    sessionHdr[10] = ((height ushr 8) and 0xFF).toByte()
                    sessionHdr[11] = (height and 0xFF).toByte()
                    out.write(sessionHdr)
                    out.flush()

                    // Send cached SPS/PPS (or VPS/SPS/PPS) immediately if available.
                    initialConfig?.let { cfg ->
                        writePacket(out, FramePacket(0L, FLAG_CONFIG, rotationCode, cfg))
                    }

                    while (alive.get() && running.get()) {
                        val pkt = synchronized(lock) {
                            while (queue.isEmpty() && alive.get() && running.get()) {
                                lock.wait(250)
                            }
                            if (!alive.get() || !running.get()) null else queue.pollFirst()
                        } ?: continue

                        writePacket(out, pkt)
                    }
                } catch (e: Exception) {
                    if (alive.get()) {
                        Log.d("AWA-RAW", "Client disconnected: ${e.message}")
                    }
                } finally {
                    close()
                    if (clients.remove(this)) {
                        val rem = clientCount.decrementAndGet().coerceAtLeast(0)
                        Log.i("AWA-RAW", "Client removed, active=$rem")
                        onClientDisconnected()
                    }
                    try {
                        out?.close()
                    } catch (_: Exception) {
                    }
                }
            }, "AWA-RawClient").apply {
                isDaemon = true
                start()
            }
        }

        fun enqueue(pkt: FramePacket, isConfig: Boolean) {
            if (!alive.get()) return
            var requestIdr = false
            synchronized(lock) {
                if (isConfig) {
                    // Always keep config at the head ahead of keyframes.
                    queue.clear()
                    queue.addLast(pkt)
                    lock.notifyAll()
                    return
                }
                val isKey = (pkt.flags.toInt() and FLAG_KEYFRAME.toInt()) != 0
                if (awaitingKeyframe) {
                    if (!isKey) {
                        return
                    }
                    awaitingKeyframe = false
                }
                if (queue.size >= MAX_QUEUED_FRAMES) {
                    // Slow client: drop stale queued frames and snap to the next keyframe.
                    val before = queue.size
                    queue.removeIf { (it.flags.toInt() and FLAG_CONFIG.toInt()) == 0 }
                    val removed = (before - queue.size).coerceAtLeast(0)
                    if (removed > 0) droppedFrames.addAndGet(removed.toLong())
                    if (!isKey) {
                        droppedFrames.incrementAndGet()
                        awaitingKeyframe = true
                        val now = System.nanoTime()
                        if (now - lastDropRequestNs > 500_000_000L) {
                            lastDropRequestNs = now
                            requestIdr = true
                        }
                        return
                    }
                }
                queue.addLast(pkt)
                lock.notifyAll()
            }
            if (requestIdr) {
                onKeyframeNeeded()
            }
        }

        private fun writePacket(out: OutputStream, pkt: FramePacket) {
            val pts = pkt.ptsUs
            hdrBuf[0] = ((pts ushr 56) and 0xFF).toByte()
            hdrBuf[1] = ((pts ushr 48) and 0xFF).toByte()
            hdrBuf[2] = ((pts ushr 40) and 0xFF).toByte()
            hdrBuf[3] = ((pts ushr 32) and 0xFF).toByte()
            hdrBuf[4] = ((pts ushr 24) and 0xFF).toByte()
            hdrBuf[5] = ((pts ushr 16) and 0xFF).toByte()
            hdrBuf[6] = ((pts ushr 8) and 0xFF).toByte()
            hdrBuf[7] = (pts and 0xFF).toByte()
            hdrBuf[8] = pkt.flags
            hdrBuf[9] = pkt.rotationCode
            hdrBuf[10] = 0
            hdrBuf[11] = 0
            val sz = pkt.data.size
            hdrBuf[12] = ((sz ushr 24) and 0xFF).toByte()
            hdrBuf[13] = ((sz ushr 16) and 0xFF).toByte()
            hdrBuf[14] = ((sz ushr 8) and 0xFF).toByte()
            hdrBuf[15] = (sz and 0xFF).toByte()
            out.write(hdrBuf)
            out.write(pkt.data)
            out.flush()
        }

        fun close() {
            if (!alive.compareAndSet(true, false)) return
            synchronized(lock) {
                queue.clear()
                lock.notifyAll()
            }
            try {
                socket.close()
            } catch (_: Exception) {
            }
        }
    }
}

package com.sjbtechnologies.awa

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log

/**
 * Starts only the lightweight TCP (:8555) and HTTP/WS (:8080) control listeners
 * on boot or app update — Camera2 stays closed (`0.0%` CPU) until a PC client
 * connects or sends a control request.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        if (action == Intent.ACTION_BOOT_COMPLETED ||
            action == Intent.ACTION_MY_PACKAGE_REPLACED ||
            action == "android.intent.action.QUICKBOOT_POWERON"
        ) {
            try {
                Log.i("AWA", "BootReceiver ($action): initializing idle stream listener (camera off)")
                AwaStreamHost.ensureInitialized(context, autoPauseInitially = true)
            } catch (e: Exception) {
                Log.w("AWA", "BootReceiver init failed: ${e.message}")
            }
        }
    }
}

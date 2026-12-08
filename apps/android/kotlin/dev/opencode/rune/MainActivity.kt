package dev.opencode.rune

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import dev.rune.RuneActivity

/**
 * The launcher activity: Rune's own edge-to-edge host, plus a foreground service so the
 * bundled OpenCode server is not reaped while the app is in the background.
 */
class MainActivity : RuneActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        ServerService.start(this)
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), NOTIFICATION_REQUEST)
        }
    }

    private companion object {
        const val NOTIFICATION_REQUEST = 7
    }
}

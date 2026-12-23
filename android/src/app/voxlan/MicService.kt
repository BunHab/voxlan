package app.voxlan

import android.annotation.SuppressLint
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.os.Process
import kotlin.concurrent.thread
import kotlin.system.exitProcess

/** Keeps the mic running with the screen off. */
class MicService : Service() {
    @Volatile private var running = false
    private var wake: PowerManager.WakeLock? = null
    private var wifi: WifiManager.WifiLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        try {
            if (Build.VERSION.SDK_INT >= 30) {
                startForeground(1, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
            } else {
                startForeground(1, notification())
            }
        } catch (e: RuntimeException) {
            Phone.failed(false, "Open voxlan on the phone to turn the microphone on.")
            stopSelf()
            return START_NOT_STICKY
        }
        if (!running) {
            running = true
            on = true
            stayAwake()
            thread(name = "voxlan-mic") { record() }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        running = false
        on = false
        wake?.release()
        wifi?.release()
    }

    /** Swiping the app away means stop, not "keep listening quietly". Exiting also hangs up. */
    override fun onTaskRemoved(rootIntent: Intent?) {
        stopSelf()
        exitProcess(0)
    }

    private fun giveUp(why: String) {
        Phone.failed(false, why)
        stopSelf()
    }

    @SuppressLint("MissingPermission")
    private fun record() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
        val format = AudioFormat.ENCODING_PCM_FLOAT
        val least = AudioRecord.getMinBufferSize(RATE, AudioFormat.CHANNEL_IN_MONO, format)
        val mic = try {
            AudioRecord(MediaRecorder.AudioSource.MIC, RATE, AudioFormat.CHANNEL_IN_MONO, format, maxOf(least, FRAME * 4 * 4))
        } catch (e: RuntimeException) {
            return giveUp("Couldn't open the microphone.")
        }
        try {
            mic.startRecording()
            val buf = FloatArray(FRAME)
            while (running) {
                val n = mic.read(buf, 0, FRAME, AudioRecord.READ_BLOCKING)
                if (n < 0) return giveUp("The microphone stopped.")
                Phone.audio(buf, n)
            }
        } catch (e: IllegalStateException) {
            giveUp("Couldn't open the microphone. Is another app using it?")
        } finally {
            mic.release()
        }
    }

    @Suppress("DEPRECATION")
    private fun stayAwake() {
        wake = getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "voxlan:mic")
            .apply { acquire() }
        // Without this Wi-Fi naps between packets, and the sound arrives in lumps.
        wifi = applicationContext.getSystemService(WifiManager::class.java)
            .createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "voxlan:mic")
            .apply { acquire() }
    }

    private fun notification(): Notification {
        val channel = NotificationChannel("live", "Microphone in use", NotificationManager.IMPORTANCE_LOW)
        getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, "live")
            .setSmallIcon(R.drawable.ic_live)
            .setContentTitle("Your microphone is on")
            .setContentText("Tap to mute or disconnect")
            .setContentIntent(open)
            .setOngoing(true)
            .build()
    }

    companion object {
        @Volatile var on = false
            private set
        private const val RATE = 48_000
        private const val FRAME = 480
    }
}

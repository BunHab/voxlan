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

/**
 * Keeps voxlan alive while it's minimized or the phone sleeps. Android only lets the microphone
 * open for a service that was started on screen, so this starts with the app and stays until
 * quit. It only listens while a computer is connected.
 */
class MicService : Service() {
    @Volatile private var recording: Thread? = null
    private lateinit var wake: PowerManager.WakeLock
    private lateinit var wifi: WifiManager.WifiLock

    override fun onBind(intent: Intent?): IBinder? = null

    @Suppress("DEPRECATION")
    override fun onCreate() {
        wake = getSystemService(PowerManager::class.java).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "voxlan:mic")
        wake.setReferenceCounted(false)
        // Without this Wi-Fi naps between packets, and the sound arrives in lumps.
        wifi = applicationContext.getSystemService(WifiManager::class.java).createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "voxlan:mic")
        wifi.setReferenceCounted(false)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == QUIT) {
            quit()
            return START_NOT_STICKY
        }
        try {
            if (Build.VERSION.SDK_INT >= 30) {
                startForeground(1, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
            } else {
                startForeground(1, notification())
            }
        } catch (e: RuntimeException) {
            giveUp("Open voxlan on the phone to turn the microphone on.")
            return START_NOT_STICKY
        }
        current = this
        listen(Phone.wantsMic)
        return START_NOT_STICKY
    }

    /** Main thread only. */
    fun listen(on: Boolean) {
        if (on && recording == null) {
            wake.acquire()
            wifi.acquire()
            thread(start = false, name = "voxlan-mic") { record() }.also { recording = it; it.start() }
        } else if (!on) {
            recording = null
            wifi.release()
            rest()
        }
        getSystemService(NotificationManager::class.java).notify(1, notification())
    }

    /** Stays awake a while longer to find the computer again. After that it looks whenever the phone wakes up. */
    fun rest() {
        if (recording == null) wake.acquire(10 * 60 * 1000L)
    }

    override fun onDestroy() {
        recording = null
        if (current === this) current = null
        wake.release()
        wifi.release()
    }

    /** Swiping the app away is quitting too. */
    override fun onTaskRemoved(rootIntent: Intent?) = quit()

    /** Exiting hangs up, so the computer knows right away. */
    private fun quit() {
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
            while (recording === Thread.currentThread()) {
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

    private fun notification(): Notification {
        val channel = NotificationChannel("live", "Running in the background", NotificationManager.IMPORTANCE_LOW)
        getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val quit = PendingIntent.getService(this, 1, Intent(this, MicService::class.java).setAction(QUIT), PendingIntent.FLAG_IMMUTABLE)
        val live = recording != null
        return Notification.Builder(this, "live")
            .setSmallIcon(R.drawable.ic_live)
            .setContentTitle(if (live) "Your computer is using this mic" else "Waiting for your computer")
            .setContentText(if (live) "Tap to mute or disconnect" else "The microphone is off")
            .addAction(Notification.Action.Builder(null, "Quit", quit).build())
            .setContentIntent(open)
            .setOngoing(true)
            .build()
    }

    companion object {
        /** The one running, if any. */
        var current: MicService? = null
            private set
        private const val QUIT = "quit"
        private const val RATE = 48_000
        private const val FRAME = 480
    }
}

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
 * quit, see [Phone.quitIn]. It only listens while a computer is connected.
 */
class MicService : Service() {
    @Volatile private var recording: Thread? = null
    private lateinit var wake: PowerManager.WakeLock
    private var wifi = listOf<WifiManager.WifiLock>()

    override fun onBind(intent: Intent?): IBinder? = null

    @Suppress("DEPRECATION")
    override fun onCreate() {
        wake = getSystemService(PowerManager::class.java).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "voxlan:mic")
        wake.setReferenceCounted(false)
        // Without this Wi-Fi naps between packets, and the sound arrives in lumps. The second kind
        // is better at it, but only counts while the app is on screen.
        val modes = if (Build.VERSION.SDK_INT >= 29) listOf(WifiManager.WIFI_MODE_FULL_HIGH_PERF, WifiManager.WIFI_MODE_FULL_LOW_LATENCY) else listOf(WifiManager.WIFI_MODE_FULL_HIGH_PERF)
        val manager = applicationContext.getSystemService(WifiManager::class.java)
        wifi = modes.map { manager.createWifiLock(it, "voxlan:mic").apply { setReferenceCounted(false) } }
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
            wifi.forEach { it.acquire() }
            thread(start = false, name = "voxlan-mic") { if (!stream()) record() }.also { recording = it; it.start() }
        } else if (!on) {
            recording = null
            wifi.forEach { it.release() }
            rest()
        }
        getSystemService(NotificationManager::class.java).notify(1, notification())
    }

    /** Stays awake long enough to find the computer again, or to quit if it's gone. After that it looks whenever the phone wakes up. */
    fun rest() {
        if (recording == null) wake.acquire(if (Phone.quitIn >= 0) Phone.quitIn + 30_000 else 10 * 60_000L)
    }

    override fun onDestroy() {
        recording = null
        if (current === this) current = null
        wake.release()
        wifi.forEach { it.release() }
    }

    /** Swiping the app away is quitting too. */
    override fun onTaskRemoved(rootIntent: Intent?) = quit()

    /** Exiting hangs up, so the computer knows right away. */
    fun quit() {
        stopSelf()
        exitProcess(0)
    }

    private fun giveUp(why: String) {
        Phone.failed(false, why)
        stopSelf()
    }

    /**
     * The quick way in, straight from the audio hardware on most phones. False if this phone
     * can't do it, or says it can and then goes quiet.
     */
    private fun stream(): Boolean {
        while (recording === Thread.currentThread()) {
            val stream = Phone.openStream()
            if (stream == 0L) return false
            try {
                var last = 0
                var stuck = 0
                while (recording === Thread.currentThread()) {
                    Thread.sleep(250)
                    val heard = Phone.streamed(stream)
                    // Closed because a headset came or went, so open the new one.
                    if (heard < 0) break
                    stuck = if (heard == last) stuck + 1 else 0
                    if (stuck == 4) return false
                    last = heard
                }
            } finally {
                Phone.closeStream(stream)
            }
        }
        return true
    }

    /** The way that works everywhere. */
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
        private const val FRAME = 240
    }
}

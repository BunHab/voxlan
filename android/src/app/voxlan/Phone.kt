package app.voxlan

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.annotation.SuppressLint
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import java.lang.ref.WeakReference

/** What `src/android.rs` talks to. Its calls come from any thread and get moved to the main one. */
object Phone {
    const val ASK_MIC = 7001
    const val ASK_CAMERA = 7002

    private val main = Handler(Looper.getMainLooper())
    private lateinit var app: Context
    private var activity = WeakReference<Activity>(null)
    private var wantsMic = false
    private var wantsCamera: Boolean? = null
    private var camera: Camera? = null

    @JvmStatic private external fun attach(dir: String, name: String)
    @JvmStatic external fun audio(samples: FloatArray, len: Int)
    @JvmStatic external fun jpeg(frame: ByteArray)
    @JvmStatic external fun failed(camera: Boolean, why: String)

    fun open(a: Activity) {
        app = a.applicationContext
        activity = WeakReference(a)
        System.loadLibrary("voxlan")
        val name = Settings.Global.getString(app.contentResolver, Settings.Global.DEVICE_NAME)
        attach(app.filesDir.path, name ?: android.os.Build.MODEL)
    }

    @JvmStatic fun startMic() = post {
        wantsMic = true
        if (allowed(RECORD_AUDIO, ASK_MIC)) runMic()
    }

    @JvmStatic fun stopMic() = post {
        wantsMic = false
        app.stopService(Intent(app, MicService::class.java))
    }

    @JvmStatic fun startCamera(front: Boolean) = post {
        wantsCamera = front
        if (allowed(CAMERA, ASK_CAMERA)) runCamera()
    }

    @JvmStatic fun stopCamera() = post {
        wantsCamera = null
        camera?.close()
        camera = null
    }

    /** The app is on screen again, which is the one time Android lets a mic that failed restart. */
    fun shown() {
        if (!wantsMic || MicService.on) return
        if (app.checkSelfPermission(RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) runMic() else answered(ASK_MIC, false)
    }

    fun answered(request: Int, granted: Boolean) {
        when (request) {
            ASK_MIC -> if (granted) runMic() else if (wantsMic) failed(false, "voxlan can't hear you without the microphone permission.")
            ASK_CAMERA -> if (granted) runCamera() else if (wantsCamera != null) failed(true, "The camera permission is off.")
        }
    }

    private fun runMic() {
        if (!wantsMic) return
        try {
            app.startForegroundService(Intent(app, MicService::class.java))
            askToStayAwake()
        } catch (e: RuntimeException) {
            // Android won't let an app start listening from the background.
            failed(false, "Open voxlan on the phone to turn the microphone on.")
        }
    }

    /** Some phones stop even a running mic after a while with the screen off, unless told not to. Asks once. */
    @SuppressLint("BatteryLife")
    private fun askToStayAwake() {
        val a = activity.get() ?: return
        val asked = app.getSharedPreferences("voxlan", Context.MODE_PRIVATE)
        if (asked.getBoolean("battery", false)) return
        if (app.getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(app.packageName)) return
        asked.edit().putBoolean("battery", true).apply()
        try {
            a.startActivity(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:${app.packageName}")))
        } catch (e: ActivityNotFoundException) {
            // Not every phone has this screen.
        }
    }

    private fun runCamera() {
        val front = wantsCamera ?: return
        camera?.close()
        camera = Camera(app, front).also { it.open() }
    }

    private fun allowed(permission: String, request: Int): Boolean {
        if (app.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED) return true
        val a = activity.get()
        if (a == null) answered(request, false) else a.requestPermissions(arrayOf(permission), request)
        return false
    }

    private fun post(f: () -> Unit) {
        main.post(f)
    }
}

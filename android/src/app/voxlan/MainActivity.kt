package app.voxlan

import android.content.pm.PackageManager
import android.os.Bundle
import dev.rune.RuneActivity

class MainActivity : RuneActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        Phone.open(this)
        super.onCreate(savedInstanceState)
    }

    override fun onStart() {
        super.onStart()
        Phone.shown()
    }

    override fun onUserInteraction() = Phone.stay()

    override fun onStop() {
        super.onStop()
        Phone.hidden()
    }

    override fun onRequestPermissionsResult(request: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(request, permissions, results)
        Phone.answered(request, results.firstOrNull() == PackageManager.PERMISSION_GRANTED)
    }
}

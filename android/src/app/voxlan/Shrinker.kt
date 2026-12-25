package app.voxlan

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.opengl.Matrix
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Has the graphics chip turn the camera's pictures upright and shrink them, which leaves little for the processor to do.
 * Pictures are no more than [longest] on either side. They go to memory, or right to the video chip. Belongs to the thread that made it.
 */
class Shrinker(longest: Int) {
    private val display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
    private val config: EGLConfig
    private val toMemory: Int
    private val toFilm: Int
    private val memory: EGLSurface
    private var film: EGLSurface? = null
    val lens: SurfaceTexture

    private val seen = FloatArray(16)
    private val turn = FloatArray(16)
    private val both = FloatArray(16)
    var mirror = false
    /** How much of each colour goes into each, see EFFECTS in `src/camera/mod.rs`. */
    var colors = floatArrayOf(1f, 0f, 0f, 0f, 1f, 0f, 0f, 0f, 1f)

    init {
        EGL14.eglInitialize(display, null, 0, null, 0)
        // The first can do both, but not everything has one of those.
        config = checkNotNull(pick(EGL14.EGL_PBUFFER_BIT or EGL14.EGL_WINDOW_BIT, EGLExt.EGL_RECORDABLE_ANDROID, 1) ?: pick(EGL14.EGL_PBUFFER_BIT))
        val context = EGL14.eglCreateContext(display, config, EGL14.EGL_NO_CONTEXT, intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0)
        // Four bytes to a pixel, and half as much colour below the light.
        val size = intArrayOf(EGL14.EGL_WIDTH, longest / 4, EGL14.EGL_HEIGHT, longest * 3 / 2, EGL14.EGL_NONE)
        memory = EGL14.eglCreatePbufferSurface(display, config, size, 0)
        check(EGL14.eglMakeCurrent(display, memory, memory, context))

        toMemory = link(NV21)
        toFilm = link(PLAIN)
        val corners = ByteBuffer.allocateDirect(32).order(ByteOrder.nativeOrder()).asFloatBuffer().put(floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f))
        corners.position(0)
        // A copy on the chip. Pointed at the one here, it draws nothing anymore once that's collected.
        val buffer = IntArray(1)
        GLES20.glGenBuffers(1, buffer, 0)
        GLES20.glBindBuffer(GLES20.GL_ARRAY_BUFFER, buffer[0])
        GLES20.glBufferData(GLES20.GL_ARRAY_BUFFER, 32, corners, GLES20.GL_STATIC_DRAW)
        GLES20.glVertexAttribPointer(0, 2, GLES20.GL_FLOAT, false, 0, 0)
        GLES20.glEnableVertexAttribArray(0)

        val texture = IntArray(1)
        GLES20.glGenTextures(1, texture, 0)
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texture[0])
        for (filter in listOf(GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_TEXTURE_MAG_FILTER)) {
            GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, filter, GLES20.GL_LINEAR)
        }
        lens = SurfaceTexture(texture[0])
    }

    private fun pick(kinds: Int, vararg more: Int): EGLConfig? {
        val want = intArrayOf(
            EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8, EGL14.EGL_ALPHA_SIZE, 8,
            EGL14.EGL_SURFACE_TYPE, kinds, EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT, *more, EGL14.EGL_NONE,
        )
        val found = arrayOfNulls<EGLConfig>(1)
        EGL14.eglChooseConfig(display, want, 0, found, 0, 1, IntArray(1), 0)
        return found[0]
    }

    private fun link(fragment: String): Int {
        val program = GLES20.glCreateProgram()
        for ((kind, code) in listOf(GLES20.GL_VERTEX_SHADER to CORNERS, GLES20.GL_FRAGMENT_SHADER to HEAD + fragment)) {
            val shader = GLES20.glCreateShader(kind)
            GLES20.glShaderSource(shader, code)
            GLES20.glCompileShader(shader)
            GLES20.glAttachShader(program, shader)
        }
        GLES20.glBindAttribLocation(program, 0, "corner")
        GLES20.glLinkProgram(program)
        val linked = IntArray(1)
        GLES20.glGetProgramiv(program, GLES20.GL_LINK_STATUS, linked, 0)
        check(linked[0] != 0) { GLES20.glGetProgramInfoLog(program) }
        return program
    }

    /** From here on [film] draws there. `null` lets go of it. */
    fun aim(canvas: Surface?) {
        film?.let {
            EGL14.eglMakeCurrent(display, memory, memory, EGL14.eglGetCurrentContext())
            EGL14.eglDestroySurface(display, it)
        }
        film = canvas?.let { EGL14.eglCreateWindowSurface(display, config, it, intArrayOf(EGL14.EGL_NONE), 0) }
        check(film != EGL14.EGL_NO_SURFACE) { "nothing to draw on" }
    }

    /** Hands the newest picture to the video chip. */
    fun film(width: Int, height: Int, screen: Int, front: Boolean) {
        val film = checkNotNull(film)
        check(EGL14.eglMakeCurrent(display, film, film, EGL14.eglGetCurrentContext()))
        draw(toFilm, width, height, width, height, screen, front)
        EGLExt.eglPresentationTimeANDROID(display, film, lens.timestamp)
        check(EGL14.eglSwapBuffers(display, film)) { "the video chip is gone" }
    }

    /** Writes the newest picture to [out] as NV21. [screen] is how far the screen is turned, in degrees. */
    fun shrink(width: Int, height: Int, screen: Int, front: Boolean, out: ByteArray) {
        check(EGL14.eglMakeCurrent(display, memory, memory, EGL14.eglGetCurrentContext()))
        draw(toMemory, width, height, width / 4, height * 3 / 2, screen, front)
        GLES20.glReadPixels(0, 0, width / 4, height * 3 / 2, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, ByteBuffer.wrap(out))
    }

    private fun draw(program: Int, width: Int, height: Int, across: Int, down: Int, screen: Int, front: Boolean) {
        GLES20.glUseProgram(program)
        lens.getTransformMatrix(seen)
        Matrix.setIdentityM(turn, 0)
        Matrix.translateM(turn, 0, 0.5f, 0.5f, 0f)
        // Android hands out the front camera as a mirror.
        if (front != mirror) Matrix.scaleM(turn, 0, -1f, 1f, 1f)
        Matrix.rotateM(turn, 0, (if (front) screen else -screen).toFloat(), 0f, 0f, 1f)
        Matrix.translateM(turn, 0, -0.5f, -0.5f, 0f)
        Matrix.multiplyMM(both, 0, seen, 0, turn, 0)
        GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(program, "turn"), 1, false, both, 0)
        // By columns there, by rows here. Nobody turns it around in version 2.
        val columns = FloatArray(9) { colors[it % 3 * 3 + it / 3] }
        GLES20.glUniformMatrix3fv(GLES20.glGetUniformLocation(program, "colors"), 1, false, columns, 0)
        GLES20.glUniform2f(GLES20.glGetUniformLocation(program, "size"), width.toFloat(), height.toFloat())
        GLES20.glViewport(0, 0, across, down)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
    }

    fun close() {
        lens.release()
        film?.let { EGL14.eglDestroySurface(display, it) }
        val context = EGL14.eglGetCurrentContext()
        EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
        EGL14.eglDestroySurface(display, memory)
        EGL14.eglDestroyContext(display, context)
        EGL14.eglReleaseThread()
    }

    private companion object {
        const val CORNERS = "attribute vec2 corner; void main() { gl_Position = vec4(corner, 0.0, 1.0); }"

        const val HEAD = """#extension GL_OES_EGL_image_external : require
            precision highp float;
            uniform samplerExternalOES film;
            uniform mat4 turn;
            uniform mat3 colors;
            uniform vec2 size;

            vec3 at(float x, float y) {
                return clamp(colors * texture2D(film, (turn * vec4(x / size.x, 1.0 - y / size.y, 0.0, 1.0)).xy).rgb, 0.0, 1.0);
            }"""

        /** Memory starts at the top, this at the bottom. */
        const val PLAIN = """
            void main() {
                gl_FragColor = vec4(at(gl_FragCoord.x, size.y - gl_FragCoord.y), 1.0);
            }"""

        /** Every pixel it draws is four bytes of NV21: four of light, or two of red and blue. */
        const val NV21 = """
            float light(float x, float y) {
                return dot(at(x, y), vec3(0.299, 0.587, 0.114));
            }
            vec2 color(float x, float y) {
                vec3 c = at(x, y);
                return vec2(dot(c, vec3(0.5, -0.4187, -0.0813)), dot(c, vec3(-0.1687, -0.3313, 0.5))) + 0.502;
            }
            void main() {
                float x = floor(gl_FragCoord.x) * 4.0;
                float y = floor(gl_FragCoord.y);
                if (y < size.y) {
                    y += 0.5;
                    gl_FragColor = vec4(light(x + 0.5, y), light(x + 1.5, y), light(x + 2.5, y), light(x + 3.5, y));
                } else {
                    y = (y - size.y) * 2.0 + 1.0;
                    gl_FragColor = vec4(color(x + 1.0, y), color(x + 3.0, y));
                }
            }"""
    }
}

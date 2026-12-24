package app.voxlan

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.opengl.Matrix
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Zero-copy OpenGL ES 2.0 renderer that draws the camera's [SurfaceTexture] straight onto a
 * hardware [android.media.MediaCodec] input [Surface] with upright rotation and front-camera
 * un-mirroring. Never calls `glReadPixels`, and keeps a 1x1 pbuffer so the [SurfaceTexture]
 * stays alive across orientation changes when the encoder surface is recreated.
 *
 * Belongs strictly to the camera thread that created it.
 */
class GlRenderer {
    private val display: EGLDisplay = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
    private val config: EGLConfig
    private val context: EGLContext
    private val dummy: EGLSurface
    private var output: EGLSurface = EGL14.EGL_NO_SURFACE
    private val program: Int
    private val turnLoc: Int
    private val texId: Int
    val film: SurfaceTexture

    private val seen = FloatArray(16)
    private val turn = FloatArray(16)
    private val both = FloatArray(16)

    init {
        EGL14.eglInitialize(display, null, 0, null, 0)
        val configs = arrayOfNulls<EGLConfig>(1)
        val want = intArrayOf(
            EGL14.EGL_RED_SIZE, 8,
            EGL14.EGL_GREEN_SIZE, 8,
            EGL14.EGL_BLUE_SIZE, 8,
            EGL14.EGL_ALPHA_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
            EGL14.EGL_SURFACE_TYPE, EGL14.EGL_WINDOW_BIT or EGL14.EGL_PBUFFER_BIT,
            EGL_RECORDABLE_ANDROID, 1,
            EGL14.EGL_NONE,
        )
        val count = IntArray(1)
        EGL14.eglChooseConfig(display, want, 0, configs, 0, 1, count, 0)
        if (configs[0] == null) {
            val fallback = intArrayOf(
                EGL14.EGL_RED_SIZE, 8,
                EGL14.EGL_GREEN_SIZE, 8,
                EGL14.EGL_BLUE_SIZE, 8,
                EGL14.EGL_ALPHA_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
                EGL14.EGL_SURFACE_TYPE, EGL14.EGL_WINDOW_BIT or EGL14.EGL_PBUFFER_BIT,
                EGL14.EGL_NONE,
            )
            EGL14.eglChooseConfig(display, fallback, 0, configs, 0, 1, count, 0)
        }
        config = checkNotNull(configs[0]) { "no recordable EGL config" }
        context = EGL14.eglCreateContext(
            display, config, EGL14.EGL_NO_CONTEXT,
            intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0,
        )
        dummy = EGL14.eglCreatePbufferSurface(
            display, config,
            intArrayOf(EGL14.EGL_WIDTH, 1, EGL14.EGL_HEIGHT, 1, EGL14.EGL_NONE), 0,
        )
        check(EGL14.eglMakeCurrent(display, dummy, dummy, context))

        program = GLES20.glCreateProgram()
        for ((kind, code) in listOf(GLES20.GL_VERTEX_SHADER to VERT, GLES20.GL_FRAGMENT_SHADER to FRAG)) {
            val shader = GLES20.glCreateShader(kind)
            GLES20.glShaderSource(shader, code)
            GLES20.glCompileShader(shader)
            GLES20.glAttachShader(program, shader)
        }
        GLES20.glLinkProgram(program)
        val linked = IntArray(1)
        GLES20.glGetProgramiv(program, GLES20.GL_LINK_STATUS, linked, 0)
        check(linked[0] != 0) { GLES20.glGetProgramInfoLog(program) }
        GLES20.glUseProgram(program)

        val corners = ByteBuffer.allocateDirect(32).order(ByteOrder.nativeOrder()).asFloatBuffer()
            .put(floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f))
        corners.position(0)
        val cornerLoc = GLES20.glGetAttribLocation(program, "corner")
        GLES20.glVertexAttribPointer(cornerLoc, 2, GLES20.GL_FLOAT, false, 0, corners)
        GLES20.glEnableVertexAttribArray(cornerLoc)
        turnLoc = GLES20.glGetUniformLocation(program, "turn")

        val textures = IntArray(1)
        GLES20.glGenTextures(1, textures, 0)
        texId = textures[0]
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texId)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)
        film = SurfaceTexture(texId)
    }

    /** Attaches a new encoder input [Surface], replacing any previous one without losing the context. */
    fun attachOutput(surface: Surface) {
        detachOutput()
        output = EGL14.eglCreateWindowSurface(display, config, surface, intArrayOf(EGL14.EGL_NONE), 0)
        check(output != EGL14.EGL_NO_SURFACE) { "eglCreateWindowSurface failed" }
        check(EGL14.eglMakeCurrent(display, output, output, context))
    }

    fun detachOutput() {
        EGL14.eglMakeCurrent(display, dummy, dummy, context)
        if (output != EGL14.EGL_NO_SURFACE) {
            EGL14.eglDestroySurface(display, output)
            output = EGL14.EGL_NO_SURFACE
        }
    }

    /** Renders the current [film] frame directly to the attached encoder surface. */
    fun draw(width: Int, height: Int, screen: Int, front: Boolean, timestampNs: Long) {
        if (output == EGL14.EGL_NO_SURFACE) return
        film.getTransformMatrix(seen)
        Matrix.setIdentityM(turn, 0)
        Matrix.translateM(turn, 0, 0.5f, 0.5f, 0f)
        if (front) Matrix.scaleM(turn, 0, -1f, 1f, 1f)
        Matrix.rotateM(turn, 0, (if (front) screen else -screen).toFloat(), 0f, 0f, 1f)
        Matrix.translateM(turn, 0, -0.5f, -0.5f, 0f)
        Matrix.multiplyMM(both, 0, seen, 0, turn, 0)

        GLES20.glViewport(0, 0, width, height)
        GLES20.glUniformMatrix4fv(turnLoc, 1, false, both, 0)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
        EGLExt.eglPresentationTimeANDROID(display, output, timestampNs)
        EGL14.eglSwapBuffers(display, output)
    }

    fun close() {
        detachOutput()
        film.release()
        GLES20.glDeleteTextures(1, intArrayOf(texId), 0)
        GLES20.glDeleteProgram(program)
        EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
        EGL14.eglDestroySurface(display, dummy)
        EGL14.eglDestroyContext(display, context)
        EGL14.eglReleaseThread()
    }

    private companion object {
        const val EGL_RECORDABLE_ANDROID = 0x3142

        const val VERT = """
            attribute vec2 corner;
            uniform mat4 turn;
            varying vec2 uv;
            void main() {
                gl_Position = vec4(corner, 0.0, 1.0);
                vec2 tc = corner * 0.5 + 0.5;
                uv = (turn * vec4(tc, 0.0, 1.0)).xy;
            }
        """

        const val FRAG = """#extension GL_OES_EGL_image_external : require
            precision mediump float;
            uniform samplerExternalOES film;
            varying vec2 uv;
            void main() {
                gl_FragColor = texture2D(film, uv);
            }
        """
    }
}

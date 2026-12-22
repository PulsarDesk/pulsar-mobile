package dev.pulsar.video

import android.Manifest
import android.app.Activity
import android.app.NotificationChannel
import android.app.PictureInPictureParams
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.UiModeManager
import android.app.WallpaperManager
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.LinearGradient
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.PixelFormat
import android.graphics.Rect
import android.graphics.Shader
import android.graphics.SurfaceTexture
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaRecorder
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.wifi.WifiManager
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import android.util.Base64
import android.util.Log
import android.util.Rational
import android.view.Gravity
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.TextureView
import android.view.View
import android.view.ViewGroup
import android.webkit.WebView
import android.widget.FrameLayout
import androidx.activity.result.ActivityResult
import androidx.core.app.ActivityCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.OnPictureInPictureModeChangedProvider
import androidx.core.app.OnUserLeaveHintProvider
import androidx.core.content.ContextCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.JSArray
import app.tauri.plugin.Plugin
import java.io.ByteArrayOutputStream
import java.io.File
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.LinkedBlockingDeque

// W5-native: max pane slots — was 0..1, now supports up to 4 (quadrant grid).
private const val MAX_PANES = 4
/** RTP payload type of uncompressed audio (pulsar-core `audio::L16_PAYLOAD_TYPE`). */
private const val L16_PAYLOAD_TYPE = 98
/** 2.20: a fatal decoder error before this many output frames counts as an options crash. */
private const val OPTION_CRASH_FRAMES = 30L
// Identity-image (avatar) square edge + wire-size cap — matches the desktop
// avatar.rs AVATAR_EDGE/MAX_AVATAR_BYTES so peer rendering is consistent.
private const val AVATAR_EDGE = 96
private const val MAX_AVATAR_BYTES = 14000

// W6-host-notify: notification id for the incoming-connection-request heads-up.
// Distinct from the HostService foreground notification (id 2).
private const val REQUEST_NOTIF_ID = 7
/** How long a running copy keeps CPU and Wi-Fi on without being asked again. */
private const val COPY_AWAKE_MS = 180_000L
// 2.21: "screen sharing stopped" notice (the projection ended outside Pulsar).
private const val PROJ_STOPPED_NOTIF_ID = 8

@InvokeArg
class AttachArgs {
    var color: String? = null
    var slot: Int = 0
}

/**
 * W5-native: position panes in a named layout.
 * layout: "single" (default), "left-right", "top-bottom", "quad"
 * For "left-right" slot 0 goes LEFT, slot 1 goes RIGHT.
 * For "top-bottom" slot 0 goes TOP, slot 1 goes BOTTOM.
 * For "quad" slot 0=top-left, 1=top-right, 2=bottom-left, 3=bottom-right.
 */
@InvokeArg
class PositionPanesArgs {
    var layout: String = "single"
}

/**
 * W5-native: HDR color mode for a pane's SurfaceView.
 * mode: "sdr" | "hdr10" | "hlg"
 */
@InvokeArg
class SetHdrModeArgs {
    var slot: Int = 0
    var mode: String = "sdr"  // "sdr" | "hdr10" | "hlg"
}

/**
 * Pinch-zoom / pan transform for a slot, expressed as the video's DESTINATION
 * rect on screen, NORMALIZED to the surface [0..1] (w/h may exceed 1 when zoomed
 * in). Normalized so the CSS-pixel webview and the device-pixel native surface
 * agree regardless of devicePixelRatio. JS computes it aspect-correctly from the
 * video size (reported via the `video-size` event); native just applies it.
 */
@InvokeArg
class VideoTransformArgs {
    var slot: Int = 0
    var x: Float = 0f
    var y: Float = 0f
    var w: Float = 1f
    var h: Float = 1f
}

@InvokeArg
class VideoSizeArgs {
    var slot: Int = 0
}

/** Clipboard sync: the change counter the caller last saw (-1 = read regardless). */
@InvokeArg
class ClipPollArgs {
    var seq: Long = -1
    /** Baseline only: when the session opened (System.currentTimeMillis). A clip set after
     *  it is a real copy, not the baseline, even if Pulsar only got focus later. 0 = unknown. */
    var since: Long = 0
}

@InvokeArg
class ClipWriteArgs {
    var text: String = ""
}

/** A received file or folder, as Rust saved it. */
@InvokeArg
class ReceivedArgs {
    var paths: List<String> = emptyList()
    var name: String = ""
}

@InvokeArg
class KeepArgs {
    var uris: List<String> = emptyList()
    var only: Boolean = false
}

@InvokeArg
class PickArgs {
    var folder: Boolean = false
}

@InvokeArg
class AwakeArgs {
    var on: Boolean = false
}

/** Received file: a content:// URI from finishReceived + its MIME type ("" = look it up). */
@InvokeArg
class UriArgs {
    var uri: String = ""
    var mime: String = ""
}

@InvokeArg
class PadFeedArgs {
    var port: Int = 0
    var token: String = ""
}

@InvokeArg
class PadRumbleArgs {
    var pad: Int = 0
    var large: Int = 0
    var small: Int = 0
}

@InvokeArg
class Ds5UsbPollArgs {
    var fresh: Boolean = false
}

@InvokeArg
class Ds5UsbCloseArgs {
    var id: Int = 0
    var failed: Boolean = false
}

@InvokeArg
class DecoderCapsArgs {
    var width: Int = 0
    var height: Int = 0
}

@InvokeArg
class StreamFpsArgs {
    var slot: Int = 0
    var fps: Int = 0
}

@InvokeArg
class StartStreamArgs {
    var mime: String? = null
    var slot: Int = 0
}

@InvokeArg
class VoiceFeedArgs {
    var data: String? = null
}

@InvokeArg
class RingStartArgs {
    var data: String? = null
    var system: Boolean = false
}

@InvokeArg
class CallServiceArgs {
    var on: Boolean = false
}

@InvokeArg
class CallNotifyArgs {
    /** The caller's name (the notification text is composed here, in the app's language). */
    var title: String = ""
    var body: String = ""
}

@InvokeArg
class FeedAudioArgs {
    var data: String? = null
    /** RTP payload type: 97 = Opus, 98 = uncompressed L16 (big-endian interleaved stereo). */
    var pt: Int = 97
}

@InvokeArg
class FeedAuArgs {
    var data: String? = null
    var slot: Int = 0
}

@InvokeArg
class HostArgs {
    var port: Int = 0
    var audio_port: Int = 0
    var codec: String? = null
    var width: Int = 0
    var height: Int = 0
    var fps: Int = 0
    var bitrate_kbps: Int = 0
    // "normal" / "short_gop" / "intra_refresh" (adaptive streaming loss recovery).
    var loss_recovery: String? = null
    // Host epoch the stream request saw (Rust `host_epoch`): a start older than the last
    // stopHost is stale and skipped (see `hostStopEpoch`).
    var epoch: Long = 0
}

@InvokeArg
class StopHostArgs {
    var epoch: Long = 0
}

@InvokeArg
class GestureArgs {
    var x1: Double = 0.0
    var y1: Double = 0.0
    var x2: Double = 0.0
    var y2: Double = 0.0
}

// App-UI language for notification strings (tr/en/ru/kk/zh).
@InvokeArg
class NotifLangArgs {
    var lang: String? = null
}

// Remote-control cursor: the peer drives a virtual pointer we render as a system
// overlay (captured by MediaProjection, so it shows in the stream) and inject gestures at.
@InvokeArg
class PointerAbsArgs {
    var x: Double = 0.0
    var y: Double = 0.0
}

@InvokeArg
class PointerRelArgs {
    var dx: Double = 0.0
    var dy: Double = 0.0
}

@InvokeArg
class PointerBtnArgs {
    // pulsar-core mouse_button ids: 0 left, 1 right, 2 middle, 3 back, 4 forward.
    var button: Int = 0
    var down: Boolean = false
    // The session ended or lost control: lift the finger if it is down, do nothing else.
    var letGo: Boolean = false
}

@InvokeArg
class ScrollArgs {
    var dx: Double = 0.0
    var dy: Double = 0.0
}

@InvokeArg
class KeyArgs {
    var code: Int = 0
    var down: Boolean = false
}

@InvokeArg
class CharArgs {
    var text: String = ""
}

@InvokeArg
class PointerCaptureArgs {
    var on: Boolean = false
}

@InvokeArg
class PipAutoArgs {
    var on: Boolean = false
}

@InvokeArg
class SetAudioMutedArgs {
    var muted: Boolean = false
}

@InvokeArg
class SetAspectArgs {
    var slot: Int = 0
    var mode: String = "fit"  // "fit" | "fill" | "stretch"
}

@InvokeArg
class SetOrientationArgs {
    // "auto" (free portrait↔landscape), "landscape", or "portrait". Legacy callers may
    // still send `landscape: Boolean`; honored as a fallback when `mode` is absent.
    var mode: String? = null
    var landscape: Boolean = false
}

@InvokeArg
class NotifyRequestArgs {
    var peer: String? = null
}

@InvokeArg
class StatusBarArgs {
    var lightTheme: Boolean = true
    var setting: String? = null
}

/** In-app update (see Updater.kt). `size` = the release asset's byte size (0 = unknown). */
@InvokeArg
class UpdateArgs {
    var url: String? = null
    var version: String? = null
    var size: Long = 0
}

/**
 * Native video surface(s) UNDER a transparent Tauri WebView (Path A).
 * One [Pane] per slot: slot 0 single/fullscreen, slot 0+1 = split (stacked or side-by-side),
 * slots 0-3 = 2x2 quad layout. W5-native bumps the cap from 2 to MAX_PANES.
 * Audio (M5) is shared and tied to slot 0.
 */
@TauriPlugin
class PulsarVideoPlugin(private val activity: Activity) : Plugin(activity) {
    private val TAG = "PulsarVideo"
    private var webView: WebView? = null
    // W5-native: bumped from 2 panes to MAX_PANES
    private val panes = Array(MAX_PANES) { Pane(it) }

    // --- live audio (M5): Opus → MediaCodec(audio/opus) → AudioPlayout (steered AudioTrack);
    // raw L16 skips the decoder ---
    private val audioLock = Any()
    private var audioCodec: MediaCodec? = null
    private var audioPlayout: AudioPlayout? = null
    /** Scratch for decoded / unpacked PCM handed to [audioPlayout]. */
    private var audioPcm = ShortArray(0)
    private var audioConfigured = false
    // Audio decode error containment: one invalid opus packet makes c2.android.opus.decoder
    // fail FATALLY (C2 err 14 → MediaCodec dead). Recover by releasing + reconfiguring on the
    // next packet; if the codec keeps dying (poison packet STREAM — the fatal error surfaces
    // one packet late, so a consecutive-failure counter would oscillate 0↔1 and never trip),
    // count REBUILDS in a time window and disable audio for the session. The alternative is a
    // per-packet exception+log storm on the main thread that starved the whole app (frozen
    // video), or a MediaCodec+AudioTrack rebuild every other packet.
    private var audioErrs = 0L
    private var audioRebuilds = 0
    private var audioRebuildWinMs = 0L
    private var audioDisabled = false
    /** Current gain for the AudioTrack: 1f = full volume, 0f = muted. W3-audio-mute. */
    private var audioGain = 1f
    /**
     * Monotonic presentation time (µs) for the opus decoder input. MUST advance: the
     * decoder discards output whose PTS falls inside the codec-delay/seek-preroll window
     * (OpusHead pre-skip = 3840 samples = 80 ms). Feeding every packet with PTS 0 kept
     * ALL output inside that window, so c2.android.opus.decoder emitted ZERO PCM (silent
     * audio though packets flowed + the codec was RUNNING). Incremented per packet.
     */
    private var audioPtsUs = 0L
    /** 2.20: first low-latency options level to try per decoder name (or MIME when no decoder
     *  was picked). It moves only on failures that look caused by the options: a configure
     *  rejected at a lower level (not a resource/transient error), or a fatal codec error
     *  within the first frames after configure (Moonlight's crash heuristic). Loss, corrupt
     *  AUs, buffer overflows, released codecs and busy hardware never move it; it never
     *  stores 5 (the createDecoderByType fallback, possibly software). Process lifetime: a
     *  clean stream at level N says nothing about N-1, so it does not decay. */
    private val decoderStartTry = java.util.concurrent.ConcurrentHashMap<String, Int>()
    /** Per-pane aspect mode: "fit" | "fill" | "stretch". W3-aspect. W5-native: 4 slots. */
    private val aspectMode = Array(MAX_PANES) { "fit" }
    /** W5-native: current layout — "single" | "left-right" | "top-bottom" | "quad". */
    private var currentLayout = "single"

    // --- W4-mic: AudioRecord mic upstream (phone mic → host via DataMsg::Audio) ---
    /** True while AudioRecord is capturing. */
    private val micRunning = AtomicBoolean(false)
    /** Background capture thread — non-null while running. */
    private var micThread: Thread? = null
    /**
     * Ring buffer of captured PCM frames (~20 ms each at 48k mono s16le = 1920 bytes/frame).
     * Bounded at 50 frames (~1 second) so a slow Rust consumer doesn't grow unbounded.
     * The W4-rust-client `mic_start` Tauri command drains this via a separate poll loop
     * and sends each frame as `DataMsg::Audio`. This buffer is package-accessible so
     * the Rust side could poll it via JNI in a future optimization, but for now it is
     * only read by `pollMicFrame` below.
     */
    val micBuffer = LinkedBlockingDeque<ByteArray>(50)
    /** Permission request code for RECORD_AUDIO. */
    private val MIC_PERM_CODE = 0x4D49 // 'MI'
    private val NOTIF_PERM_CODE = 0x4E4F // 'NO'

    // --- mobile host (M16): MediaProjection → MediaCodec encoder → RTP → loopback UDP ---
    private var projection: MediaProjection? = null
    private var hostEncoder: HostEncoder? = null
    private var hPort = 0
    private var hAudioPort = 0
    private var hMime = "video/avc"
    private var hW = 0
    private var hH = 0
    private var hFps = 0 // 0 = the client asked for none: HostEncoder.plan's default
    private var hKbps = 0

    /** Whether OUR activity is currently resumed (foreground). Drives notifyRequest's
     *  "only alert when the in-app sheet is invisible" gate. */
    @Volatile private var appResumed = false

    /**
     * Clipboard sync (the Rust watcher polls [clipboardPoll]): bumped by the system's
     * clip-changed listener (only delivered while we are focused on Android 10+, e.g. a copy
     * inside the app) and on every resume (a copy in another app is never reported to us).
     */
    private val clipSeq = AtomicLong(0)
    /** ClipDescription timestamp of the clip last returned (API 26+): a resume that finds the
     *  same clip is not read again, so Android 12+ doesn't toast "Pulsar pasted from your
     *  clipboard" each time the user switches back. */
    @Volatile private var clipStampSeen = 0L

    /**
     * LAN discovery: Android drops INBOUND multicast (pulsar-core's Discovery on
     * 239.255.71.21) unless this lock is held. Acquired once in [load] and held for
     * the app's lifetime — the Tauri Plugin base class has no destroy lifecycle to
     * release it in, the OS reclaims it with the process anyway, and the power cost
     * of a MulticastLock on a screen-on device is negligible.
     */
    private var multicastLock: WifiManager.MulticastLock? = null

    override fun load(webView: WebView) {
        super.load(webView)
        this.webView = webView
        // MulticastLock so Discovery's recv loop actually sees other devices' announces.
        // try/catch: a missing/odd WifiManager (some TVs, emulators) must never kill init.
        try {
            val wm = activity.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            multicastLock = wm.createMulticastLock("pulsar-discovery").apply { setReferenceCounted(false); acquire() }
            Log.i(TAG, "multicast lock acquired (LAN discovery receive)")
        } catch (e: Exception) { Log.w(TAG, "multicast lock failed: ${e.message}") }
        // "Stop sharing" tapped on the foreground-service notification → tell the JS
        // layer to go offline (it owns the host lifecycle; tears capture + service down).
        HostService.onStopRequest = {
            activity.runOnUiThread {
                this.webView?.evaluateJavascript(
                    "window.dispatchEvent(new Event('pulsar-stop-host'))", null
                )
            }
        }
        appResumed = true // load runs with the activity in the foreground
        try {
            (activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager)
                .addPrimaryClipChangedListener { clipSeq.incrementAndGet() }
        } catch (e: Exception) { Log.w(TAG, "clipboard listener failed: ${e.message}") }
        activity.application.registerActivityLifecycleCallbacks(
            object : android.app.Application.ActivityLifecycleCallbacks {
                override fun onActivityResumed(a: android.app.Activity) {
                    if (a !== activity) return
                    appResumed = true
                    clipSeq.incrementAndGet()
                    // Back from another app mid-stream: some OEMs show the bars again.
                    if (immersive) a.window.decorView.post { if (immersive) applyImmersive(true) }
                }
                override fun onActivityPaused(a: android.app.Activity) { if (a === activity) appResumed = false }
                override fun onActivityCreated(a: android.app.Activity, b: android.os.Bundle?) {}
                override fun onActivityStarted(a: android.app.Activity) {}
                override fun onActivityStopped(a: android.app.Activity) {}
                override fun onActivitySaveInstanceState(a: android.app.Activity, b: android.os.Bundle) {}
                override fun onActivityDestroyed(a: android.app.Activity) {}
            }
        )
        installPipHooks()
    }

    // ---------------- commands ----------------

    @Command
    fun attach(invoke: Invoke) {
        val args = invoke.parseArgs(AttachArgs::class.java)
        val pane = panes[args.slot.coerceIn(0, MAX_PANES - 1)]
        args.color?.let { try { pane.fillColor = Color.parseColor(it) } catch (_: Exception) {} }
        val wv = webView ?: run { invoke.reject("webView not available yet"); return }
        activity.runOnUiThread {
            try {
                val parent = ensureWebViewTransparent() ?: run { invoke.reject("no parent ViewGroup"); return@runOnUiThread }
                pane.ensureSurface(parent)
                relayout()
                val ret = JSObject(); ret.put("ok", true)
                ret.put("detail", "slot ${pane.slot} surface in ${parent.javaClass.simpleName}")
                invoke.resolve(ret)
            } catch (e: Exception) { invoke.reject("attach failed: ${e.message}") }
        }
    }

    @Command
    fun startStream(invoke: Invoke) {
        val args = invoke.parseArgs(StartStreamArgs::class.java)
        val pane = panes[args.slot.coerceIn(0, MAX_PANES - 1)]
        val mime = args.mime ?: "video/hevc"
        if (webView == null) { invoke.reject("webView not available yet"); return }
        activity.runOnUiThread {
            try {
                val parent = ensureWebViewTransparent() ?: run { invoke.reject("no parent ViewGroup"); return@runOnUiThread }
                pane.ensureSurface(parent)
                pane.arm(mime)
                val auPort = pane.ensureAuSocket() // raw AU feed (bypasses per-frame IPC)
                relayout()
                startStreamService()
                val ret = JSObject(); ret.put("ok", true); ret.put("detail", "port=$auPort")
                invoke.resolve(ret)
            } catch (e: Exception) { invoke.reject("startStream failed: ${e.message}") }
        }
    }

    @Command
    fun feedAu(invoke: Invoke) {
        val args = invoke.parseArgs(FeedAuArgs::class.java)
        val pane = panes[args.slot.coerceIn(0, MAX_PANES - 1)]
        val b64 = args.data ?: run { invoke.reject("no data"); return }
        val au = Base64.decode(b64, Base64.DEFAULT)
        // Enqueue + return immediately; the pane's decoder thread does the blocking
        // decode so the Rust read loop never stalls (the 120 fps latency fix).
        pane.enqueue(au)
        val ret = JSObject(); ret.put("ok", true)
        invoke.resolve(ret)
    }

    @Command
    fun feedAudio(invoke: Invoke) {
        val args = invoke.parseArgs(FeedAudioArgs::class.java)
        val b64 = args.data ?: run { invoke.reject("no data"); return }
        val pkt = Base64.decode(b64, Base64.DEFAULT)
        var ok = false
        synchronized(audioLock) {
            try {
                if (!audioDisabled && pkt.isNotEmpty()) {
                    if (args.pt == L16_PAYLOAD_TYPE) {
                        // Uncompressed (the "Raw" audio quality): no decoder, straight to playout.
                        playL16Locked(pkt)
                        ok = audioPlayout != null
                    } else {
                        if (!audioConfigured) configureAudioLocked()
                        if (audioConfigured) feedAudioPacketLocked(pkt)
                        ok = audioConfigured
                    }
                }
            } catch (e: Exception) {
                // A fatal decode error leaves the MediaCodec permanently dead ("Released
                // state" on every later call). Tear it down so the NEXT packet rebuilds a
                // fresh decoder (~10 ms glitch) instead of feeding the corpse forever.
                audioErrs++
                if (audioErrs <= 3 || audioErrs % 500 == 0L) Log.e(TAG, "feedAudio error #$audioErrs", e)
                releaseAudioLocked()
                // Circuit breaker on rebuild RATE (not consecutiveness — the fatal error
                // surfaces on the packet AFTER the poison one, so successes interleave).
                val now = android.os.SystemClock.elapsedRealtime()
                if (now - audioRebuildWinMs > 10_000) { audioRebuildWinMs = now; audioRebuilds = 0 }
                audioRebuilds++
                if (audioRebuilds >= 5) {
                    audioDisabled = true
                    Log.e(TAG, "audio decoder died $audioRebuilds times in 10s — audio disabled for this session")
                }
            }
        }
        val ret = JSObject(); ret.put("ok", ok); invoke.resolve(ret)
    }

    @Command
    fun playTest(invoke: Invoke) {
        val pane = panes[0]
        if (webView == null) { invoke.reject("webView not available yet"); return }
        activity.runOnUiThread {
            try {
                val parent = ensureWebViewTransparent() ?: run { invoke.reject("no parent ViewGroup"); return@runOnUiThread }
                pane.ensureSurface(parent)
                relayout()
                pane.playCanned()
                val ret = JSObject(); ret.put("ok", true); ret.put("detail", "canned decode")
                invoke.resolve(ret)
            } catch (e: Exception) { invoke.reject("playTest failed: ${e.message}") }
        }
    }

    @Command
    fun stopStream(invoke: Invoke) {
        val slot = invoke.parseArgs(FeedAuArgs::class.java).slot.coerceIn(0, MAX_PANES - 1)
        activity.runOnUiThread {
            panes[slot].release()
            streamFps[slot] = 0
            if (panes.none { it.active }) {
                releaseAudio(); stopStreamService(); padInput.stopAllRumble()
                // No stream left: release held pad input (no more events reach PadInput).
                padInput.neutralizeAll()
            }
            // Drop the refresh vote a moment later, not now: a restream is stopStream +
            // startStream + setStreamFps, and resetting the display mode in between would
            // switch the panel twice (a visible blank on some devices).
            voteHandler.removeCallbacks(clearVote)
            voteHandler.postDelayed(clearVote, 1500L)
            relayout()
            val ret = JSObject(); ret.put("ok", true); invoke.resolve(ret)
        }
    }

    @Command
    fun detach(invoke: Invoke) {
        activity.runOnUiThread {
            try {
                panes.forEach { it.release() }
                streamFps.fill(0)
                voteHandler.removeCallbacks(clearVote)
                applyFrameRateVote()
                padInput.stopAllRumble()
                padInput.neutralizeAll()
                releaseAudio()
                stopStreamService()
                // No stream left: leaving the app must not shrink an empty window into PiP.
                pipAuto = false
                refreshPipParams()
                webView?.setBackgroundColor(Color.TRANSPARENT) // body paints opaque; WHITE flashed in dark theme
                val ret = JSObject(); ret.put("ok", true); ret.put("detail", "detached")
                invoke.resolve(ret)
            } catch (e: Exception) { invoke.reject("detach failed: ${e.message}") }
        }
    }

    // ---------------- mobile host (M16) ----------------

    // Loss-recovery mode the client asked for ("normal" / "short_gop" / "intra_refresh");
    // applied when the encoder is created — a running MediaCodec keeps its GOP.
    private var hRecovery: String = "normal"

    // Start/stop ordering (Rust `host_epoch`): the highest epoch a stopHost carried, and the
    // epoch of the start waiting on the screen-capture permission dialog. Rust spawns the
    // start but stops synchronously on teardown, and the user may answer the dialog long after
    // the client left: a start older than the last stop must not capture or take the screen
    // wake lock (nothing would release it until the next stopHost).
    @Volatile private var hostStopEpoch: Long = 0
    @Volatile private var pendingStartEpoch: Long = 0

    private fun hostStartStale(epoch: Long): Boolean {
        val stale = epoch < hostStopEpoch
        if (stale) Log.i(TAG, "startHost: stale (epoch $epoch < stop $hostStopEpoch) — skipped")
        return stale
    }

    @Command
    fun startHost(invoke: Invoke) {
        val a = invoke.parseArgs(HostArgs::class.java)
        if (hostStartStale(a.epoch)) {
            val r = JSObject(); r.put("ok", false); r.put("detail", "stale"); invoke.resolve(r); return
        }
        hPort = a.port; hAudioPort = a.audio_port
        // The client picks from the codecs hostEncoderCaps advertised; anything this phone
        // cannot encode (an old client's pick) falls back to H.264, which every client takes.
        hMime = HostEncoder.mimeFor(a.codec).let { m ->
            if (m == "video/avc" || HostEncoder.bestEncoder(m) != null) m else "video/avc"
        }
        hW = a.width; hH = a.height; hFps = a.fps; hKbps = a.bitrate_kbps
        hRecovery = a.loss_recovery ?: "normal"
        if (projectionLost) {
            // The projection was stopped outside Pulsar while sessions were up; they are
            // being ended (hostStatus). A restream from one of them must not open the
            // permission dialog from the background. stopHost (last session gone) re-arms.
            invoke.reject("screen projection stopped"); return
        }
        if (projection != null) {
            val epoch = a.epoch
            // Checked again on the UI thread: a stopHost may land between here and there.
            activity.runOnUiThread { if (!hostStartStale(epoch)) { startCapture(); acquireHostScreenLock() } }
            val r = JSObject(); r.put("ok", true); invoke.resolve(r); return
        }
        pendingStartEpoch = a.epoch
        val mpm = activity.getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        startActivityForResult(invoke, mpm.createScreenCaptureIntent(), "onProjResult")
    }

    @ActivityCallback
    fun onProjResult(invoke: Invoke, result: ActivityResult) {
        Log.i(TAG, "onProjResult rc=${result.resultCode} data=${result.data != null}")
        if (result.resultCode != Activity.RESULT_OK || result.data == null) {
            invoke.reject("screen capture permission denied")
            return
        }
        // The session ended while the dialog was open: do not start sharing now.
        val epoch = pendingStartEpoch
        if (hostStartStale(epoch)) { invoke.reject("host stopped"); return }
        // Android 14+: the mediaProjection FGS must be RUNNING before getMediaProjection
        // (else SecurityException). startForegroundService is async → wait briefly.
        val svc = Intent(activity, HostService::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) activity.startForegroundService(svc) else activity.startService(svc)
        val rc = result.resultCode
        val data = result.data!!
        // Android 14+: getMediaProjection is illegal until the mediaProjection FGS is actually
        // foregrounded. startForegroundService is async, so RETRY getMediaProjection — it throws
        // SecurityException ("requires a foreground service…") as a precondition check (the token
        // is NOT consumed) until the FGS is up. Retrying beats the flaky shared-ready-flag.
        val handler = android.os.Handler(android.os.Looper.getMainLooper())
        var tries = 0
        val attempt = object : Runnable {
            override fun run() {
                if (hostStartStale(epoch)) {
                    activity.stopService(Intent(activity, HostService::class.java))
                    invoke.reject("host stopped"); return
                }
                try {
                    val mpm = activity.getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                    val p = mpm.getMediaProjection(rc, data) ?: throw IllegalStateException("getMediaProjection returned null")
                    projection = p
                    // Before createVirtualDisplay (API 34+ requires a registered callback).
                    watchProjection(p)
                    startCapture()
                    acquireHostScreenLock()
                    registerRotationListener()
                    val r = JSObject(); r.put("ok", true); invoke.resolve(r)
                } catch (e: SecurityException) {
                    if (tries++ < 40) { handler.postDelayed(this, 100); return }
                    Log.e(TAG, "getMediaProjection: FGS not ready after retries", e)
                    invoke.reject("foreground service not ready")
                } catch (e: Exception) {
                    Log.e(TAG, "projection/capture failed", e)
                    invoke.reject("projection: ${e.message}")
                }
            }
        }
        handler.post(attempt)
    }

    @Command
    fun stopHost(invoke: Invoke) {
        val a = try { invoke.parseArgs(StopHostArgs::class.java) } catch (_: Exception) { null }
        // Set before posting: a start's UI-thread block queued earlier sees it and skips.
        if (a != null && a.epoch > hostStopEpoch) hostStopEpoch = a.epoch
        activity.runOnUiThread {
            unregisterRotationListener()
            releaseHostScreenLock()
            hostEncoder?.stop(); hostEncoder = null
            // Clear the field BEFORE stop(): onStop fires for our own stop too, and the
            // callback ignores a projection that is no longer the current one.
            val p = projection
            projection = null
            projectionLost = false
            try { p?.stop() } catch (_: Exception) {}
            hideCursor()
            activity.stopService(Intent(activity, HostService::class.java))
            val r = JSObject(); r.put("ok", true); invoke.resolve(r)
        }
    }

    // ---- 2.21: the projection ended without us (system "Stop sharing" chip, another app
    // took the projection, a lock-screen policy). The VirtualDisplay then shows nothing new
    // and Android 14+ refuses a second createVirtualDisplay on the same token, so the stream
    // cannot be saved: stop the encoder, tell the sessions (hostStatus -> Rust ends them with
    // a reason) and the person at the phone (notification + JS event). The next session asks
    // for the permission again (startHost with no projection).

    /** Bumped on every external projection stop; each Rust host session ends when it moves. */
    @Volatile private var projectionStopGen = 0
    /** Set by an external projection stop until the sessions are gone (stopHost). */
    @Volatile private var projectionLost = false

    private fun watchProjection(p: MediaProjection) {
        p.registerCallback(object : MediaProjection.Callback() {
            override fun onStop() {
                activity.runOnUiThread {
                    if (projection !== p) return@runOnUiThread // our own stopHost, or an old token
                    Log.w(TAG, "MediaProjection stopped outside Pulsar - ending the host stream")
                    unregisterRotationListener()
                    hostEncoder?.stop(); hostEncoder = null
                    projection = null
                    hideCursor()
                    projectionLost = true
                    projectionStopGen++
                    activity.stopService(Intent(activity, HostService::class.java))
                    notifyProjectionStopped()
                    webView?.evaluateJavascript(
                        "window.dispatchEvent(new Event('pulsar-projection-stopped'))", null
                    )
                }
            }
        }, android.os.Handler(android.os.Looper.getMainLooper()))
    }

    private fun notifyProjectionStopped() {
        try {
            if (Build.VERSION.SDK_INT >= 33 &&
                ContextCompat.checkSelfPermission(activity, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
            ) return
            val nm = activity.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            // Its own channel: HostService creates "pulsar_host" first at IMPORTANCE_LOW (the
            // ongoing notice) and Android ignores a later importance change, so posting here
            // was silent with no heads-up, exactly when the user is in another app.
            val chan = "pulsar_host_alert"
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                nm.createNotificationChannel(NotificationChannel(chan, NotifI18n.t(activity, "chanHostAlert"), NotificationManager.IMPORTANCE_HIGH))
            }
            val launch = activity.packageManager.getLaunchIntentForPackage(activity.packageName)
            val pi = launch?.let {
                PendingIntent.getActivity(activity, 8, it, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
            }
            val n = NotificationCompat.Builder(activity, chan)
                .setSmallIcon(activity.applicationInfo.icon)
                .setContentTitle(NotifI18n.t(activity, "projStoppedTitle"))
                .setContentText(NotifI18n.t(activity, "projStoppedText"))
                .setStyle(NotificationCompat.BigTextStyle().bigText(NotifI18n.t(activity, "projStoppedText")))
                .setAutoCancel(true)
                .apply { if (pi != null) setContentIntent(pi) }
                .build()
            nm.notify(PROJ_STOPPED_NOTIF_ID, n)
        } catch (e: Exception) { Log.w(TAG, "projection-stopped notification failed: ${e.message}") }
    }

    /** Native-only (Rust host sessions poll it): `stopGen` = projectionStopGen; `message` =
     *  the end reason sent to the viewer. It crosses the wire, so it is always English. */
    @Command
    fun hostStatus(invoke: Invoke) {
        val r = JSObject()
        r.put("ok", true)
        r.put("stopGen", projectionStopGen)
        r.put("message", "Screen sharing was stopped on the phone")
        invoke.resolve(r)
    }

    /** Client keyframe request (MediaNack([0])): force an immediate IDR on the running encoder. */
    @Command
    fun hostRequestSync(invoke: Invoke) {
        hostEncoder?.requestSyncFrame()
        val r = JSObject(); r.put("ok", hostEncoder != null); invoke.resolve(r)
    }

    // Remote control (M16 polish): inject the peer's pointer via the AccessibilityService.
    @Command
    fun hostGesture(invoke: Invoke) {
        val a = invoke.parseArgs(GestureArgs::class.java)
        val dm = activity.resources.displayMetrics
        val w = dm.widthPixels; val h = dm.heightPixels
        Log.i(TAG, "hostGesture ${a.x1},${a.y1} instance=${PulsarA11yService.instance != null}")
        PulsarA11yService.instance?.gesture(
            (a.x1 * w).toFloat(), (a.y1 * h).toFloat(),
            (a.x2 * w).toFloat(), (a.y2 * h).toFloat()
        )
        val r = JSObject(); r.put("ok", PulsarA11yService.instance != null); invoke.resolve(r)
    }

    // ── Remote-control virtual cursor ──────────────────────────────────────────
    // A PC (or any client) controls this phone by driving a virtual pointer. Since a
    // phone has no OS cursor, we render one as a SYSTEM OVERLAY (TYPE_APPLICATION_OVERLAY)
    // that MediaProjection composites into the captured frame — so the operator SEES the
    // pointer in the video on their end and can aim. Motion arrives as absolute
    // (PointerMotion, sent once on click-in) or relative deltas (evdev-grab, the desktop's
    // native-render capture); we accumulate both into `cursorX/Y` in screen px. A press
    // records the down point; the release dispatches a tap/swipe from down→current via the
    // AccessibilityService. `displayMetrics` is re-read each event so the cursor + injection
    // stay correct across rotation.
    private var cursorX = 0f
    private var cursorY = 0f
    private var cursorSeeded = false
    private var downX = 0f
    private var downY = 0f
    private var downTime = 0L
    private var cursorView: View? = null
    private var cursorParams: android.view.WindowManager.LayoutParams? = null

    private inner class CursorView(ctx: Context) : View(ctx) {
        private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.WHITE; style = Paint.Style.FILL
        }
        private val stroke = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.parseColor("#111111"); style = Paint.Style.STROKE
            strokeWidth = 2.5f; strokeJoin = Paint.Join.ROUND
        }
        override fun onDraw(c: Canvas) {
            // Classic arrow pointer, hotspot ≈ top-left corner.
            val s = width.toFloat()
            val p = android.graphics.Path()
            p.moveTo(s * 0.06f, s * 0.04f)
            p.lineTo(s * 0.06f, s * 0.80f)
            p.lineTo(s * 0.27f, s * 0.60f)
            p.lineTo(s * 0.41f, s * 0.92f)
            p.lineTo(s * 0.55f, s * 0.85f)
            p.lineTo(s * 0.41f, s * 0.55f)
            p.lineTo(s * 0.70f, s * 0.53f)
            p.close()
            c.drawPath(p, fill)
            c.drawPath(p, stroke)
        }
    }

    // Cursor math + overlay placement + a11y injection all share the REAL display space so
    // they stay aligned (esp. after rotation, when the backgrounded activity's own metrics
    // can lag the physical display).
    private fun screenSize(): Pair<Int, Int> = realDisplaySize()

    /** Add the overlay cursor if allowed (needs "draw over other apps"); no-op without it. */
    private fun ensureCursor() {
        if (cursorView != null) return
        if (Build.VERSION.SDK_INT >= 23 && !Settings.canDrawOverlays(activity)) return
        val px = (22 * activity.resources.displayMetrics.density).toInt().coerceAtLeast(16)
        val v = CursorView(activity)
        @Suppress("DEPRECATION")
        val overlayType = if (Build.VERSION.SDK_INT >= 26)
            android.view.WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY
        else
            android.view.WindowManager.LayoutParams.TYPE_PHONE
        // FLAG_LAYOUT_IN_SCREEN is load-bearing: without it the overlay's (0,0) sits BELOW
        // the status bar / display cutout, so the drawn cursor rode ~one-cutout-height lower
        // than the injected touch point (the operator saw it "under" their mouse). With it,
        // lp.x/y are true display coordinates — the same space MediaProjection captures and
        // the AccessibilityService injects into.
        @Suppress("DEPRECATION")
        val lp = android.view.WindowManager.LayoutParams(
            px, px,
            overlayType,
            android.view.WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                android.view.WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                android.view.WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS or
                android.view.WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN,
            PixelFormat.TRANSLUCENT
        )
        // Let the window extend into the cutout/notch band too — otherwise the system nudges
        // it out of that area and the top-of-screen region stays unreachable/offset.
        if (Build.VERSION.SDK_INT >= 28) {
            lp.layoutInDisplayCutoutMode =
                android.view.WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
        }
        lp.gravity = Gravity.TOP or Gravity.START
        lp.x = cursorX.toInt(); lp.y = cursorY.toInt()
        try {
            activity.windowManager.addView(v, lp)
            cursorView = v; cursorParams = lp
        } catch (e: Exception) {
            Log.w(TAG, "cursor overlay add failed: ${e.message}")
        }
    }

    private fun moveCursor() {
        val v = cursorView ?: return
        val lp = cursorParams ?: return
        lp.x = cursorX.toInt(); lp.y = cursorY.toInt()
        try { activity.windowManager.updateViewLayout(v, lp) } catch (_: Exception) {}
    }

    private fun hideCursor() {
        cursorSeeded = false
        val v = cursorView ?: return
        cursorView = null; cursorParams = null
        try { activity.windowManager.removeView(v) } catch (_: Exception) {}
    }

    /** Absolute pointer move (normalized 0..1), sent once on click-in. */
    @Command
    fun hostPointerAbs(invoke: Invoke) {
        val a = invoke.parseArgs(PointerAbsArgs::class.java)
        val (w, h) = screenSize()
        cursorX = (a.x * w).toFloat().coerceIn(0f, w - 1f)
        cursorY = (a.y * h).toFloat().coerceIn(0f, h - 1f)
        cursorSeeded = true
        activity.runOnUiThread {
            ensureCursor(); moveCursor()
            PulsarA11yService.instance?.takeIf { it.dragging }?.dragMove(cursorX, cursorY)
        }
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /** Relative pointer move (evdev px deltas); accumulate into the virtual cursor. */
    @Command
    fun hostPointerRel(invoke: Invoke) {
        val a = invoke.parseArgs(PointerRelArgs::class.java)
        val (w, h) = screenSize()
        if (!cursorSeeded) { cursorX = w * 0.5f; cursorY = h * 0.5f; cursorSeeded = true }
        cursorX = (cursorX + a.dx.toFloat()).coerceIn(0f, w - 1f)
        cursorY = (cursorY + a.dy.toFloat()).coerceIn(0f, h - 1f)
        activity.runOnUiThread {
            ensureCursor(); moveCursor()
            PulsarA11yService.instance?.takeIf { it.dragging }?.dragMove(cursorX, cursorY)
        }
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /**
     * Press/release. API 26+: streamed as a live continued-stroke drag — the finger goes
     * down on press, follows pointer moves in real time, lifts on release (so drags act
     * WHILE dragging, not replayed after). Older API: fall back to the old replay of one
     * anchor→cursor stroke on release.
     */
    @Command
    fun hostPointerButton(invoke: Invoke) {
        val a = invoke.parseArgs(PointerBtnArgs::class.java)
        val (dw, dh) = screenSize()
        Log.i(TAG, "pointerButton ${a.button} down=${a.down} cursor=${cursorX.toInt()},${cursorY.toInt()} display=${dw}x${dh}")
        val svc = PulsarA11yService.instance
        when (a.button) {
            0, 2 -> {} // left / middle: the tap / drag finger below
            1 -> {
                // Right click → long-press at the cursor: Android's context-menu / selection
                // gesture (there is no secondary button for a touch screen). On the press, as
                // a desktop shows its menu; the release has nothing left to do.
                if (a.down) activity.runOnUiThread { svc?.longPress(cursorX, cursorY) }
                val r = JSObject(); r.put("ok", svc != null); invoke.resolve(r); return
            }
            3 -> {
                // Back side button → the Back action (on the press; the release is inert).
                if (a.down) activity.runOnUiThread { svc?.back() }
                val r = JSObject(); r.put("ok", svc != null); invoke.resolve(r); return
            }
            else -> {
                // Forward (4): Android has no "forward" navigation action. Dropped.
                val r = JSObject(); r.put("ok", false); invoke.resolve(r); return
            }
        }
        if (a.down) {
            downX = cursorX; downY = cursorY; downTime = System.currentTimeMillis()
            activity.runOnUiThread { svc?.dragStart(cursorX, cursorY) }
        } else {
            activity.runOnUiThread {
                if (svc != null && svc.dragging) {
                    svc.dragEnd(cursorX, cursorY)
                } else if (!a.letGo) {
                    // Fallback (API<26 or the live stroke got cancelled): replay one stroke.
                    val elapsed = (System.currentTimeMillis() - downTime).coerceIn(0L, 2000L)
                    svc?.gesture(downX, downY, cursorX, cursorY, elapsed)
                }
            }
        }
        val r = JSObject(); r.put("ok", svc != null); invoke.resolve(r)
    }

    /** Mouse wheel (both axes) → a short swipe at the cursor (content scrolls with the wheel
     *  direction). A notch on both axes at once is one diagonal swipe. */
    @Command
    fun hostScroll(invoke: Invoke) {
        val a = invoke.parseArgs(ScrollArgs::class.java)
        val (w, h) = screenSize()
        // Wheel dy>0 = scroll down → content moves up → finger swipes UP (sy decreases).
        // Wheel dx>0 = scroll right → content moves left → finger swipes LEFT.
        val amtY = (a.dy.toFloat() * 40f).coerceIn(-h * 0.6f, h * 0.6f)
        val amtX = (a.dx.toFloat() * 40f).coerceIn(-w * 0.6f, w * 0.6f)
        // Keep the swipe's start inside the screen far enough for the stroke to fit.
        val sy = if (amtY != 0f) cursorY.coerceIn(h * 0.15f, h * 0.85f) else cursorY
        val sx = if (amtX != 0f) cursorX.coerceIn(w * 0.15f, w * 0.85f) else cursorX
        PulsarA11yService.instance?.gesture(
            sx, sy,
            (sx - amtX).coerceIn(0f, w - 1f), (sy - amtY).coerceIn(0f, h - 1f), 110L
        )
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /**
     * Keyboard key (evdev code) from the remote client. Special keys map to Android
     * navigation / editing actions via the accessibility service — arbitrary KeyEvent
     * injection isn't possible without system permissions, so unmapped keys are dropped.
     */
    @Command
    fun hostKey(invoke: Invoke) {
        val a = invoke.parseArgs(KeyArgs::class.java)
        val svc = PulsarA11yService.instance
        activity.runOnUiThread { svc?.key(a.code, a.down) }
        val r = JSObject(); r.put("ok", svc != null); invoke.resolve(r)
    }

    /** Type a resolved Unicode string into the focused text field (layout-independent). */
    @Command
    fun hostChar(invoke: Invoke) {
        val a = invoke.parseArgs(CharArgs::class.java)
        val svc = PulsarA11yService.instance
        activity.runOnUiThread { svc?.typeText(a.text) }
        val r = JSObject(); r.put("ok", svc != null); invoke.resolve(r)
    }

    /** Is the "draw over other apps" (overlay) permission granted? Gates the visible cursor. */
    @Command
    fun overlayGranted(invoke: Invoke) {
        val ok = Build.VERSION.SDK_INT < 23 || Settings.canDrawOverlays(activity)
        val r = JSObject(); r.put("ok", ok); invoke.resolve(r)
    }

    /** Open the system "draw over other apps" settings so the user can grant the cursor overlay. */
    @Command
    fun requestOverlay(invoke: Invoke) {
        try {
            activity.startActivity(
                Intent(
                    Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
                    android.net.Uri.parse("package:${activity.packageName}")
                ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            )
        } catch (_: Exception) {}
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /** Open Android's Accessibility settings so the user can enable Pulsar control. */
    @Command
    fun openA11ySettings(invoke: Invoke) {
        // The service ships DISABLED in the manifest (android:enabled="false") so Play
        // Protect lets the APK install from a browser — see the plugin's AndroidManifest.
        // Android only lists enabled components in the accessibility settings, so switch
        // it on right before opening them. The package manager persists the state.
        try {
            activity.packageManager.setComponentEnabledSetting(
                ComponentName(activity, PulsarA11yService::class.java),
                PackageManager.COMPONENT_ENABLED_STATE_ENABLED,
                PackageManager.DONT_KILL_APP
            )
        } catch (e: Exception) { Log.w(TAG, "enable a11y component: $e") }
        activity.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /** Is the Pulsar control (AccessibilityService) currently enabled? */
    @Command
    fun a11yEnabled(invoke: Invoke) {
        val r = JSObject(); r.put("ok", isA11yGranted()); invoke.resolve(r)
    }

    // ---- In-app update (Updater.kt) -------------------------------------------------

    /** Start the APK download on a background thread (resolves immediately; poll updateStatus). */
    @Command
    fun updateDownload(invoke: Invoke) {
        val a = invoke.parseArgs(UpdateArgs::class.java)
        val url = a.url; val ver = a.version
        if (url.isNullOrEmpty() || ver.isNullOrEmpty()) { invoke.reject("url/version required"); return }
        val err = Updater.start(activity, url, ver, a.size) { ev, payload -> trigger(ev, payload) }
        if (err != null) { invoke.reject(err); return }
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /** Stop the running download and delete its .part file. */
    @Command
    fun updateCancel(invoke: Invoke) {
        Updater.cancel(activity)
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /** {downloaded, bytes, active, received, total, bps, error} for `version`. */
    @Command
    fun updateStatus(invoke: Invoke) {
        val a = invoke.parseArgs(UpdateArgs::class.java)
        invoke.resolve(Updater.status(activity, a.version ?: "", a.size))
    }

    /** Launch the system installer → {started} | {needsPermission} | {signatureMismatch} | {error}. */
    @Command
    fun updateInstall(invoke: Invoke) {
        val a = invoke.parseArgs(UpdateArgs::class.java)
        invoke.resolve(Updater.install(activity, a.version ?: ""))
    }

    /**
     * Is the control AccessibilityService DECLARED in this build? Always true for the
     * release APK (it ships the service disabled, not absent), but a build that strips the
     * service from the manifest gets a host screen that offers screen sharing only instead
     * of a permission prompt for something that cannot be granted. Asks the package manager
     * (matching disabled components) rather than checking for the class, which is always
     * compiled in.
     */
    @Command
    fun a11yAvailable(invoke: Invoke) {
        val r = JSObject(); r.put("ok", isA11yDeclared()); invoke.resolve(r)
    }

    /**
     * Will Android refuse to let the user switch the accessibility service on until they
     * unlock "restricted settings" for this app? Android 13+ locks accessibility (and
     * notification-listener) access for apps installed by anything other than an app
     * store — a browser download, a file manager — and the accessibility settings then
     * show "Restricted setting" instead of a switch. The unlock is a one-time action in
     * the app's App info page (⋮ → Allow restricted settings), which openAppInfo opens.
     * adb-installed apps (installer null) and Play-installed apps are exempt. Heuristic:
     * a stale answer only costs an extra, harmless step in the permission sheet.
     */
    @Command
    fun a11yRestricted(invoke: Invoke) {
        val restricted = Build.VERSION.SDK_INT >= 33 && try {
            val installer = activity.packageManager
                .getInstallSourceInfo(activity.packageName).installingPackageName
            installer != null && installer != "com.android.vending"
        } catch (_: Exception) { false }
        val r = JSObject(); r.put("ok", restricted); invoke.resolve(r)
    }

    /** Open this app's App info page (where "Allow restricted settings" lives). */
    @Command
    fun openAppInfo(invoke: Invoke) {
        activity.startActivity(
            Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:" + activity.packageName))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        )
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    private fun isA11yDeclared(): Boolean = try {
        activity.packageManager.getServiceInfo(
            ComponentName(activity, PulsarA11yService::class.java),
            PackageManager.MATCH_DISABLED_COMPONENTS
        )
        true
    } catch (_: PackageManager.NameNotFoundException) {
        false
    }

    /**
     * True if the user has enabled Pulsar's AccessibilityService in system settings.
     * Checks the persisted GRANTED state (ENABLED_ACCESSIBILITY_SERVICES) rather than
     * `PulsarA11yService.instance != null` (whether the service is bound THIS instant):
     * after an app reinstall the service is still enabled but not yet re-bound, so the
     * instance check wrongly reported "not granted" and the permission card never
     * disappeared. (Live input injection still gates on `instance` — see hostGesture.)
     */
    private fun isA11yGranted(): Boolean {
        val expected = ComponentName(activity.packageName, PulsarA11yService::class.java.name)
            .flattenToString()
        val enabled = Settings.Secure.getString(
            activity.contentResolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES
        ) ?: return false
        return enabled.split(':').any { it.equals(expected, ignoreCase = true) }
    }

    // ---- W3-media-native commands ------------------------------------------------

    /**
     * Mute or unmute the remote audio stream.
     * Sets the AudioTrack volume to 0 (muted) or restores the previous gain (unmuted).
     * Thread-safe via audioLock.
     */
    @Command
    fun setAudioMuted(invoke: Invoke) {
        val args = invoke.parseArgs(SetAudioMutedArgs::class.java)
        synchronized(audioLock) {
            audioGain = if (args.muted) 0f else 1f
            try {
                audioPlayout?.setVolume(audioGain)
            } catch (e: Exception) {
                Log.w(TAG, "setAudioMuted: setVolume error", e)
            }
        }
        val r = JSObject(); r.put("ok", true); r.put("muted", args.muted); invoke.resolve(r)
    }

    /**
     * Set the video surface aspect mode for a given slot.
     * mode: "fit" (letterbox, default), "fill" (crop to fill), "stretch" (distort).
     * The mode is stored and applied on the next FORMAT_CHANGED output event.
     */
    @Command
    fun setAspect(invoke: Invoke) {
        val args = invoke.parseArgs(SetAspectArgs::class.java)
        val slotIdx = args.slot.coerceIn(0, MAX_PANES - 1)
        val modeStr = when (args.mode) { "fill", "stretch" -> args.mode; else -> "fit" }
        aspectMode[slotIdx] = modeStr
        // Apply immediately to the current frame dimensions if we have a format
        panes[slotIdx].lastFormat?.let { panes[slotIdx].applyAspect(it) }
        val r = JSObject(); r.put("ok", true); r.put("mode", modeStr); invoke.resolve(r)
    }

    /**
     * Apply a local pinch-zoom transform to a slot's video surface. scale ≥ 1 (1 = fit
     * to screen), tx/ty are pixel offsets with a top-left pivot, so a frame point maps to
     * screen as scale·point + offset. The caller (JS) clamps so the scaled surface always
     * covers the screen (no empty borders = max zoom-out is the fit).
     */
    @Command
    fun setVideoTransform(invoke: Invoke) {
        val args = invoke.parseArgs(VideoTransformArgs::class.java)
        val pane = panes[args.slot.coerceIn(0, MAX_PANES - 1)]
        pane.tnX = args.x
        pane.tnY = args.y
        pane.tnW = if (args.w <= 0f) 1f else args.w
        pane.tnH = if (args.h <= 0f) 1f else args.h
        activity.runOnUiThread { pane.applyTransform() }
        val r = JSObject()
        r.put("ok", true); r.put("x", pane.tnX); r.put("y", pane.tnY); r.put("w", pane.tnW); r.put("h", pane.tnH)
        invoke.resolve(r)
    }

    /**
     * Last decoded video size for a slot, as `detail="<vw>x<vh>"` ("0x0" until the
     * first frame). JS polls this (the plugin's `video-size` trigger event is not
     * deliverable — `registerListener` is not permitted here) to drive aspect-correct
     * pinch-zoom + touch→host coordinate mapping.
     */
    @Command
    fun getVideoSize(invoke: Invoke) {
        val slot = invoke.parseArgs(VideoSizeArgs::class.java).slot.coerceIn(0, MAX_PANES - 1)
        val pane = panes[slot]
        val r = JSObject(); r.put("ok", true); r.put("detail", "${pane.videoW}x${pane.videoH}")
        invoke.resolve(r)
    }

    // ---------------- picture-in-picture (client stream) ----------------
    //
    // The manifest side (supportsPictureInPicture / resizeableActivity on MainActivity) is
    // merged in from this plugin's AndroidManifest.xml, so it survives `tauri android init`.
    // JS owns the policy: `pip_set_auto` arms auto-enter while a session streams and the user
    // setting is on; `pip_enter` is the in-session "Small window" button. Mode changes reach
    // JS as a `pulsar-pip` window event ({ pip, closed }): JS hides its overlay UI in PiP and
    // ends the session when the PiP window was closed (`closed: true`).

    /** JS armed auto-enter (a session is live and the user setting is on). */
    @Volatile private var pipAuto = false
    /** The activity is in PiP right now. UI thread. */
    private var inPip = false

    private fun pipAvailable(): Boolean =
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            activity.packageManager.hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE)

    private fun streaming(): Boolean = panes.any { it.active }

    /** Install the PiP mode-change + user-leave listeners (androidx ComponentActivity). */
    private fun installPipHooks() {
        if (!pipAvailable()) return
        try {
            val modes = activity as? OnPictureInPictureModeChangedProvider
            if (modes != null) {
                modes.addOnPictureInPictureModeChangedListener { info ->
                    onPipModeChanged(info.isInPictureInPictureMode)
                }
            } else Log.w(TAG, "pip: activity has no PiP mode-change provider")
            // Android 8-11: no auto-enter flag, so enter from onUserLeaveHint (Home / Recents).
            // 12+ enters by itself from setAutoEnterEnabled (smoother: the system animates
            // straight into PiP instead of shrinking an app that already left).
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) {
                (activity as? OnUserLeaveHintProvider)?.addOnUserLeaveHintListener {
                    if (pipAuto && streaming() && !inPip) enterPip()
                }
            }
        } catch (e: Exception) { Log.w(TAG, "pip hooks failed: ${e.message}") }
    }

    /** UI thread. */
    private fun onPipModeChanged(pip: Boolean) {
        inPip = pip
        // Closing the PiP window (its X, or a fling off-screen) stops the activity and THEN
        // reports "left PiP"; expanding it reports "left PiP" with the activity started.
        val state = (activity as? LifecycleOwner)?.lifecycle?.currentState
        val closed = !pip && state != null && !state.isAtLeast(Lifecycle.State.STARTED)
        Log.i(TAG, "pip: mode changed pip=$pip closed=$closed state=$state")
        if (pip) {
            // No input reaches the host from the PiP window: release held pad buttons and a
            // captured mouse (the PiP window is not focusable anyway).
            try { padInput.neutralizeAll() } catch (_: Exception) {}
            try { pointerCapture.set(false) } catch (_: Exception) {}
        }
        // The window size changed: re-fit the picture now and once the layout settled (JS
        // also re-fits on its resize event).
        webView?.post { relayout() }
        webView?.postDelayed({ relayout() }, 300L)
        webView?.evaluateJavascript(
            "window.dispatchEvent(new CustomEvent('pulsar-pip',{detail:{pip:$pip,closed:$closed}}))", null
        )
    }

    /**
     * Params for the current stream: its aspect ratio clamped to what Android accepts
     * (2.39:1 .. 1:2.39, else enterPictureInPictureMode throws), the picture's on-screen rect
     * as the enter animation's source, and auto-enter on 12+ while armed.
     */
    private fun buildPipParams(): PictureInPictureParams? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return null
        val live = panes.filter { it.active }
        val parent = webView?.parent as? ViewGroup
        val hasParent = parent != null && parent.width > 0 && parent.height > 0
        val single = live.size == 1 && live[0].videoW > 0 && live[0].videoH > 0
        var w = 16; var h = 9
        if (single) {
            w = live[0].videoW; h = live[0].videoH
        } else if (hasParent) {
            w = parent!!.width; h = parent.height // split: the whole layout shrinks as it is
        }
        var hint: Rect? = null
        if (hasParent) {
            val pr = Rect()
            if (parent!!.getGlobalVisibleRect(pr)) {
                hint = if (single) {
                    val p = live[0]
                    val l = pr.left + (p.tnX * parent.width).toInt()
                    val t = pr.top + (p.tnY * parent.height).toInt()
                    val r = Rect(l, t, l + (p.tnW * parent.width).toInt(), t + (p.tnH * parent.height).toInt())
                    if (r.intersect(pr)) r else pr
                } else pr
            }
        }
        val ratio = w.toDouble() / h
        val rational = when {
            ratio > 2.39 -> Rational(239, 100)
            ratio < 1 / 2.39 -> Rational(100, 239)
            else -> Rational(w, h)
        }
        val b = PictureInPictureParams.Builder().setAspectRatio(rational)
        hint?.let { if (!it.isEmpty) b.setSourceRectHint(it) }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            b.setAutoEnterEnabled(pipAuto && streaming())
            b.setSeamlessResizeEnabled(false) // video: crossfade, not a stretched live resize
        }
        return b.build()
    }

    /** Push fresh params (aspect ratio / auto-enter) to the activity. UI thread. */
    private fun refreshPipParams() {
        if (!pipAvailable()) return
        try { buildPipParams()?.let { activity.setPictureInPictureParams(it) } }
        catch (e: Exception) { Log.w(TAG, "pip: setPictureInPictureParams failed: ${e.message}") }
    }

    /** UI thread. */
    private fun enterPip(): Boolean {
        if (!pipAvailable() || !streaming()) return false
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return false
        return try {
            val params = buildPipParams() ?: return false
            activity.enterPictureInPictureMode(params)
        } catch (e: Exception) {
            // IllegalStateException: the activity does not declare supportsPictureInPicture
            // (manifest merge missing) or the user turned PiP off for Pulsar in system settings.
            Log.w(TAG, "pip: enter failed: ${e.message}"); false
        }
    }

    /** Whether this device can show Pulsar in a PiP window (API 26+ and the system feature). */
    @Command
    fun pipSupported(invoke: Invoke) {
        val r = JSObject(); r.put("ok", pipAvailable()); r.put("detail", "api ${Build.VERSION.SDK_INT}")
        invoke.resolve(r)
    }

    /** The in-session "Small window" button: enter PiP now. `ok` false when it could not. */
    @Command
    fun pipEnter(invoke: Invoke) {
        activity.runOnUiThread {
            val ok = enterPip()
            val r = JSObject(); r.put("ok", ok); r.put("detail", if (ok) "pip" else "unavailable")
            invoke.resolve(r)
        }
    }

    /** Arm (`on: true`) or disarm auto-enter on leaving the app. JS arms it while a session
     *  streams and the setting is on, and disarms it when the last session ends. */
    @Command
    fun pipSetAuto(invoke: Invoke) {
        val on = invoke.parseArgs(PipAutoArgs::class.java).on
        activity.runOnUiThread {
            pipAuto = on
            refreshPipParams()
            val r = JSObject(); r.put("ok", pipAvailable()); r.put("detail", if (on) "armed" else "off")
            invoke.resolve(r)
        }
    }


    /** Physical-mouse capture while the host pointer is locked ([PointerCapture]). */
    private val pointerCapture by lazy { PointerCapture(activity) { webView } }

    /**
     * Capture (`on: true`) or release a physical mouse. The JS input layer calls this when the
     * host reports a pointer lock (a game grabbed the mouse) and again on unlock / session end.
     * Below Android 8 there is no pointer capture: `ok` is false and nothing changes.
     */
    @Command
    fun setPointerCapture(invoke: Invoke) {
        val on = invoke.parseArgs(PointerCaptureArgs::class.java).on
        pointerCapture.set(on)
        val r = JSObject(); r.put("ok", Build.VERSION.SDK_INT >= Build.VERSION_CODES.O); r.put("on", on)
        invoke.resolve(r)
    }

    /**
     * Poll+clear a slot's decoder-failed flag (set when the decode path threw and the codec
     * was released for rebuild) and its need-IDR flag (set when an access unit was thrown
     * away before decode: the reference chain is broken), plus the decoder's counters. The
     * Rust read loop polls this on its keepalive tick, nudges the host for an IDR on either
     * flag, and compares `decoded` / `dropped` with what it fed to see a decoder that can't
     * keep up — the plugin's own `trigger()` events never reach JS in this build, so a pull
     * command is the reliable native→Rust channel.
     */
    @Command
    fun decoderStatus(invoke: Invoke) {
        val slot = invoke.parseArgs(VideoSizeArgs::class.java).slot.coerceIn(0, MAX_PANES - 1)
        val pane = panes[slot]
        // getAndSet: the feed and decoder threads raise these concurrently; a read-then-clear
        // in two steps lost a flag raised in between (no IDR asked for that drop).
        val failed = pane.decoderFailed.getAndSet(false)
        val needIdr = pane.needIdr.getAndSet(false)
        val r = JSObject(); r.put("ok", true); r.put("detail", if (failed) "failed" else "")
        r.put("needIdr", needIdr)
        r.put("decoded", pane.decodedFrames())
        r.put("dropped", pane.droppedAuCount())
        r.put("stalled", pane.stalledAuCount())
        invoke.resolve(r)
    }

    /**
     * Set the activity orientation. "auto" = FULL_SENSOR (free portrait↔landscape — used
     * by remote-desktop so rotating the phone rotates the view; SENSOR_PORTRAIT/_LANDSCAPE
     * are BOTH locks and never rotate across the portrait/landscape boundary, which is why
     * remote sessions were stuck sideways-locked). "landscape"/"portrait" pin the axis.
     */
    @Command
    fun setOrientation(invoke: Invoke) {
        val args = invoke.parseArgs(SetOrientationArgs::class.java)
        val mode = args.mode ?: if (args.landscape) "landscape" else "portrait"
        activity.requestedOrientation = when (mode) {
            "landscape" -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            "portrait" -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
            else -> ActivityInfo.SCREEN_ORIENTATION_FULL_SENSOR // "auto": free rotation
        }
        val r = JSObject(); r.put("ok", true); r.put("mode", mode); invoke.resolve(r)
    }

    /**
     * Match the system status / navigation bar icon colour to the app theme.
     * `lightTheme=true` (light app background) → dark icons; `false` (dark theme) →
     * light icons. The MainActivity sets dark icons at launch for the light default;
     * this lets js/theme.js flip them live when the user switches theme.
     *
     * `setting` (light | dark | system) also becomes the app's night mode
     * (UiModeManager.setApplicationNightMode, API 31+): the system persists it and
     * applies it to the NEXT launch's splash, which runs before any app code — so the
     * splash follows the in-app theme, not the device's. Only set when it changed
     * (the manifest handles uiMode, so the activity is not recreated).
     */
    @Command
    fun setStatusBar(invoke: Invoke) {
        val args = invoke.parseArgs(StatusBarArgs::class.java)
        activity.runOnUiThread {
            val c = WindowCompat.getInsetsController(activity.window, activity.window.decorView)
            c.isAppearanceLightStatusBars = args.lightTheme
            c.isAppearanceLightNavigationBars = args.lightTheme
        }
        val night = when (args.setting) {
            "light" -> UiModeManager.MODE_NIGHT_NO
            "dark" -> UiModeManager.MODE_NIGHT_YES
            "system" -> UiModeManager.MODE_NIGHT_AUTO
            else -> null
        }
        if (night != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val prefs = activity.getSharedPreferences("pulsar.theme", Context.MODE_PRIVATE)
            if (prefs.getInt("nightMode", -1) != night) {
                try {
                    (activity.getSystemService(Context.UI_MODE_SERVICE) as UiModeManager)
                        .setApplicationNightMode(night)
                    prefs.edit().putInt("nightMode", night).apply()
                } catch (_: Exception) {}
            }
        }
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /**
     * Read the system clipboard text. The WebView denies
     * `navigator.clipboard.readText()`, so the JS paste button calls this and
     * gets the text back in `detail`. Clipboard access needs the app focused
     * (true on a button tap) and must run on the UI thread.
     */
    @Command
    fun readClipboard(invoke: Invoke) {
        activity.runOnUiThread {
            try {
                val cm = activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                val text = cm.primaryClip?.getItemAt(0)?.coerceToText(activity)?.toString() ?: ""
                val r = JSObject(); r.put("ok", true); r.put("detail", text); invoke.resolve(r)
            } catch (e: Exception) {
                invoke.reject("clipboard read failed: ${e.message}")
            }
        }
    }

    /**
     * Clipboard sync poll (Rust watcher, every 500 ms while a session is open). Android 10+
     * lets only the focused app read the clipboard, so nothing is read unless our window has
     * focus; a change made meanwhile is picked up on the next resume.
     *
     * - `seq` == current counter → unchanged (`changed: false`, cheap, no clipboard access).
     * - not focused → `seq` is echoed back unchanged so the caller retries later.
     * - `seq` == -1 (baseline when a session opens) → on API 26+ only the clip's timestamp is
     *   recorded (`changed: false`, new `seq`): reading the text would make Android 12+ toast
     *   "pasted from your clipboard" on every connect. Older versions read the text. A clip
     *   set after `since` (the session opened before Pulsar got focus) is read instead and
     *   reported with `fresh: true`, so that copy is sent rather than swallowed as baseline.
     * - otherwise the clip is read unless its timestamp shows it is the one already returned.
     */
    @Command
    fun clipboardPoll(invoke: Invoke) {
        val a = invoke.parseArgs(ClipPollArgs::class.java)
        activity.runOnUiThread {
            val r = JSObject(); r.put("ok", true)
            val cur = clipSeq.get()
            // Android 10+ denies background reads (null clip): only read while focused.
            // Older versions allow them, and their change listener also fires in background.
            val readable = Build.VERSION.SDK_INT < Build.VERSION_CODES.Q ||
                (appResumed && activity.hasWindowFocus())
            if (cur == a.seq || !readable) {
                r.put("seq", a.seq); r.put("changed", false); invoke.resolve(r)
                return@runOnUiThread
            }
            try {
                val cm = activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                val stamp = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
                    cm.primaryClipDescription?.timestamp ?: 0L else 0L
                // Baseline taken late (the session opened while Pulsar was in the background,
                // e.g. an unattended host): a clip set AFTER the session opened is a real copy
                // the user expects to be sent, so it is read and reported (`fresh`). The stamp
                // is wall-clock on current Android; tolerate an elapsedRealtime base too.
                val since = if (a.since <= 0L || stamp == 0L) 0L
                    else if (stamp < 1_000_000_000_000L)
                        a.since - (System.currentTimeMillis() - android.os.SystemClock.elapsedRealtime())
                    else a.since
                val fresh = a.seq < 0 && since > 0L && stamp > since
                if (stamp != 0L && !fresh && (a.seq < 0 || stamp == clipStampSeen)) {
                    clipStampSeen = stamp
                    r.put("seq", cur); r.put("changed", false)
                } else {
                    val text = cm.primaryClip?.getItemAt(0)?.coerceToText(activity)?.toString() ?: ""
                    clipStampSeen = stamp
                    r.put("seq", cur); r.put("changed", true); r.put("text", text)
                    r.put("fresh", fresh)
                }
            } catch (e: Exception) {
                Log.w(TAG, "clipboard poll failed: ${e.message}")
                r.put("seq", cur); r.put("changed", false)
            }
            invoke.resolve(r)
        }
    }

    /** Clipboard sync: put a peer's text on the system clipboard (allowed in the background). */
    @Command
    fun writeClipboard(invoke: Invoke) {
        val a = invoke.parseArgs(ClipWriteArgs::class.java)
        activity.runOnUiThread {
            try {
                val cm = activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(android.content.ClipData.newPlainText("Pulsar", a.text))
                val r = JSObject(); r.put("ok", true); invoke.resolve(r)
            } catch (e: Exception) {
                Log.w(TAG, "clipboard write failed: ${e.message}")
                val r = JSObject(); r.put("ok", false); r.put("detail", e.message ?: ""); invoke.resolve(r)
            }
        }
    }

    /** The folders received files may go to; Rust uses the first it can write to. */
    @Command
    fun receivedDirs(invoke: Invoke) {
        ReceivedFiles.askForPublicDir(activity)
        val dirs = JSArray()
        dirs.put(ReceivedFiles.publicDir().path)
        ReceivedFiles.ownDir(activity)?.let { dirs.put(it.path) }
        val r = JSObject(); r.put("dirs", dirs); invoke.resolve(r)
    }

    /**
     * What a peer sent is complete, one or more files and folders: where it is for the user, and one
     * "received" notification with Open / Share (see [ReceivedFiles]). On its own thread: it may copy.
     */
    @Command
    fun finishReceived(invoke: Invoke) {
        val a = invoke.parseArgs(ReceivedArgs::class.java)
        Thread {
            val r = JSObject()
            try {
                val res = ReceivedFiles.finish(activity, a.paths.map { File(it) })
                ReceivedFiles.notifyReceived(activity, res, a.name)
                r.put("ok", true); r.put("uri", res.uri.toString())
                r.put("location", res.location); r.put("mime", res.mime)
            } catch (e: Exception) {
                Log.w(TAG, "finishReceived failed: ${e.message}")
                r.put("ok", false); r.put("error", e.message ?: e.toString())
            }
            invoke.resolve(r)
        }.start()
    }

    // ---------------- files to send ----------------

    /** The system's picker: several files, or one folder. Resolves with nothing when dismissed. */
    @Command
    fun pickDocs(invoke: Invoke) {
        val folder = invoke.parseArgs(PickArgs::class.java).folder
        activity.runOnUiThread {
            try {
                startActivityForResult(invoke, PickedDocs.pickIntent(folder), if (folder) "onFolderPicked" else "onFilesPicked")
            } catch (e: android.content.ActivityNotFoundException) {
                invoke.reject("no_app") // Android TV has no picker
            }
        }
    }

    @ActivityCallback
    fun onFilesPicked(invoke: Invoke, result: ActivityResult) = resolvePicked(invoke, result, false)

    @ActivityCallback
    fun onFolderPicked(invoke: Invoke, result: ActivityResult) = resolvePicked(invoke, result, true)

    private fun resolvePicked(invoke: Invoke, result: ActivityResult, folder: Boolean) {
        val data = result.data?.takeIf { result.resultCode == Activity.RESULT_OK }
        docsThread(invoke) { it.put("docs", if (data == null) JSArray() else PickedDocs.picked(activity, data, folder)) }
    }

    @Command
    fun describeDoc(invoke: Invoke) {
        val uri = Uri.parse(invoke.parseArgs(UriArgs::class.java).uri)
        docsThread(invoke) { r ->
            val d = PickedDocs.describe(activity, uri)
            for (k in d.keys()) r.put(k, d.get(k))
        }
    }

    @Command
    fun keepDocs(invoke: Invoke) {
        val a = invoke.parseArgs(KeepArgs::class.java)
        docsThread(invoke) { it.put("uris", PickedDocs.keep(activity, a.uris, a.only)) }
    }

    @Command
    fun listDocs(invoke: Invoke) {
        val uri = Uri.parse(invoke.parseArgs(UriArgs::class.java).uri)
        docsThread(invoke) { it.put("docs", PickedDocs.list(activity, uri)) }
    }

    @Command
    fun openDoc(invoke: Invoke) {
        val uri = Uri.parse(invoke.parseArgs(UriArgs::class.java).uri)
        docsThread(invoke) { it.put("fd", PickedDocs.open(activity, uri)) }
    }

    /** Document providers may be slow (cloud storage): never on the UI thread. */
    private fun docsThread(invoke: Invoke, work: (JSObject) -> Unit) {
        Thread {
            val r = JSObject()
            try {
                work(r)
                invoke.resolve(r)
            } catch (e: Exception) {
                invoke.reject(e.message ?: e.toString())
            }
        }.start()
    }

    // ---------------- keep a running copy going with the screen off ----------------

    // CPU and Wi-Fi stay on while a copy runs. Rust asks again once a minute, for an hour at most
    // without any progress, so the locks run out by themselves when a copy stalls or the app hangs:
    // a forgotten session cannot drain the battery overnight.
    private var copyWifi: WifiManager.WifiLock? = null
    private var copyCpu: PowerManager.WakeLock? = null
    private val copyHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private val copySleep = Runnable { releaseCopyLocks() }

    @Command
    fun copyAwake(invoke: Invoke) {
        val on = invoke.parseArgs(AwakeArgs::class.java).on
        activity.runOnUiThread {
            copyHandler.removeCallbacks(copySleep)
            if (on) {
                acquireCopyLocks()
                copyHandler.postDelayed(copySleep, COPY_AWAKE_MS)
            } else {
                releaseCopyLocks()
            }
            val r = JSObject(); r.put("ok", true); invoke.resolve(r)
        }
    }

    private fun acquireCopyLocks() {
        try {
            val pm = activity.getSystemService(Context.POWER_SERVICE) as PowerManager
            val cpu = copyCpu ?: pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "pulsar:copy")
                .apply { setReferenceCounted(false) }.also { copyCpu = it }
            cpu.acquire(COPY_AWAKE_MS)
            if (copyWifi == null) {
                val wm = activity.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                // Not LOW_LATENCY: that one only counts with the screen on.
                @Suppress("DEPRECATION")
                copyWifi = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "pulsar:copy")
                    .apply { setReferenceCounted(false); acquire() }
            }
        } catch (e: Exception) { Log.w(TAG, "copy locks failed: ${e.message}") }
    }

    private fun releaseCopyLocks() {
        try { copyWifi?.let { if (it.isHeld) it.release() } } catch (_: Exception) {}
        try { copyCpu?.let { if (it.isHeld) it.release() } } catch (_: Exception) {}
        copyWifi = null
    }

    /** Open a received file (content:// URI from finishReceived) in another app. */
    @Command
    fun openDownload(invoke: Invoke) {
        val a = invoke.parseArgs(UriArgs::class.java)
        activity.runOnUiThread {
            val r = JSObject()
            try {
                ReceivedFiles.open(activity, Uri.parse(a.uri), a.mime)
                r.put("ok", true)
            } catch (e: android.content.ActivityNotFoundException) {
                r.put("ok", false); r.put("detail", "no_app")
            } catch (e: Exception) {
                r.put("ok", false); r.put("detail", e.message ?: "")
            }
            invoke.resolve(r)
        }
    }

    /** Share a received file through the system share sheet. */
    @Command
    fun shareDownload(invoke: Invoke) {
        val a = invoke.parseArgs(UriArgs::class.java)
        activity.runOnUiThread {
            val r = JSObject()
            try {
                ReceivedFiles.share(activity, Uri.parse(a.uri), a.mime)
                r.put("ok", true)
            } catch (e: Exception) {
                r.put("ok", false); r.put("detail", e.message ?: "")
            }
            invoke.resolve(r)
        }
    }

    /** The display's HIGHEST refresh rate at its current resolution, in Hz — the Settings
     *  "frame rate = Auto" target. Not the current rate: a 90/120 Hz or LTPO panel idles at
     *  60 Hz (or lower) in the app UI, and the stream raises it (setStreamFps) once it runs.
     *  Returned in AttachResponse.detail as a decimal string. */
    @Command
    fun screenRefreshRate(invoke: Invoke) {
        val r = JSObject(); r.put("ok", true); r.put("detail", panelMaxHz().toString()); invoke.resolve(r)
    }

    private fun currentDisplay(): android.view.Display? = try {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) activity.display
        else @Suppress("DEPRECATION") activity.windowManager.defaultDisplay
    } catch (_: Exception) { null }

    /** Display modes at the current physical resolution (switching resolution for a refresh
     *  rate is never worth it here). Empty before API 23 (no Display.Mode). */
    private fun sameSizeModes(d: android.view.Display): List<android.view.Display.Mode> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) return emptyList()
        val cur = d.mode
        return d.supportedModes.filter { it.physicalWidth == cur.physicalWidth && it.physicalHeight == cur.physicalHeight }
    }

    private fun panelMaxHz(): Float = try {
        val d = currentDisplay()
        when {
            d == null -> 60f
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.M ->
                sameSizeModes(d).maxOfOrNull { it.refreshRate } ?: d.refreshRate
            else -> @Suppress("DEPRECATION") (d.supportedRefreshRates.maxOrNull() ?: d.refreshRate)
        }
    } catch (_: Exception) { 60f }

    /**
     * Native-only (Rust, not a JS command): what this device decodes, for the connect-time
     * codec choice and the fps cap. `hw` = codecs with a hardware decoder, `sw` = every
     * decodable codec (hardware or not), `maxFps` = the highest rate the decoder the pane
     * would open declares for width x height (0 = unknown), `panelHz` = panelMaxHz().
     */
    @Command
    fun decoderCaps(invoke: Invoke) {
        val a = try { invoke.parseArgs(DecoderCapsArgs::class.java) } catch (_: Exception) { DecoderCapsArgs() }
        val hw = JSArray(); val sw = JSArray(); val maxFps = JSObject()
        try {
            for ((name, mime) in DecoderProbe.CODECS) {
                val all = DecoderProbe.decodersFor(mime)
                if (all.isEmpty()) continue
                sw.put(name)
                val hwInfo = all.firstOrNull { DecoderProbe.isHardware(it) }
                if (hwInfo != null) hw.put(name)
                val use = hwInfo ?: DecoderProbe.pickDecoder(mime) ?: all.first()
                val f = DecoderProbe.maxFps(use, mime, a.width, a.height)
                maxFps.put(name, f)
                Log.i(TAG, "decoderCaps $name: hw=${hwInfo?.name} use=${use.name} maxFps=$f @${a.width}x${a.height}")
            }
        } catch (e: Exception) { Log.w(TAG, "decoderCaps error", e) }
        val r = JSObject()
        r.put("ok", true); r.put("hw", hw); r.put("sw", sw); r.put("maxFps", maxFps)
        r.put("panelHz", Math.round(panelMaxHz()))
        invoke.resolve(r)
    }

    /**
     * Native-only (Rust, not a JS command): what the active network runs over, for the
     * adaptive controller's phone-link mode (a cellular link reads its burst in the start
     * probe and stalls on handovers: it starts lower and climbs gently). `cellular` = a
     * cellular transport; `metered` = no NOT_METERED capability (a phone's Wi-Fi hotspot);
     * `vpn` = the active network is a VPN (its metered flag says little, its transports
     * include the underlying network's on recent Android). `known` = false when nothing
     * could be read.
     */
    @Command
    @Suppress("DEPRECATION") // activeNetworkInfo / TYPE_* before Android 6 only
    fun networkKind(invoke: Invoke) {
        var known = false; var cellular = false; var wifi = false; var vpn = false; var metered = false
        try {
            val cm = activity.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                val caps = cm.getNetworkCapabilities(cm.activeNetwork)
                if (caps != null) {
                    known = true
                    cellular = caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)
                    wifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                    vpn = caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
                    metered = !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
                }
            } else {
                val info = cm.activeNetworkInfo
                if (info != null) {
                    known = true
                    cellular = info.type == ConnectivityManager.TYPE_MOBILE
                    wifi = info.type == ConnectivityManager.TYPE_WIFI
                    metered = cm.isActiveNetworkMetered
                }
            }
        } catch (e: Exception) { Log.w(TAG, "networkKind error", e) }
        Log.i(TAG, "networkKind known=$known cellular=$cellular wifi=$wifi vpn=$vpn metered=$metered")
        val r = JSObject()
        r.put("known", known); r.put("cellular", cellular); r.put("wifi", wifi)
        r.put("vpn", vpn); r.put("metered", metered)
        invoke.resolve(r)
    }

    // ---------------- physical gamepads (3.1) ----------------

    /** Captures pads only while a stream is on screen (see PadInput). */
    private val padInput by lazy { PadInput(activity) { panes.any { it.active } } }

    /** Native-only: the Rust loopback port that receives pad state (pad_feed.rs). */
    @Command
    fun padFeedStart(invoke: Invoke) {
        val a = invoke.parseArgs(PadFeedArgs::class.java)
        // The token (hex) prefixes every datagram; pad_feed.rs drops anything without it.
        val tok = try {
            a.token.chunked(2).map { it.toInt(16).toByte() }.toByteArray()
        } catch (_: Exception) { ByteArray(0) }
        val ok = a.port in 1..65535 && tok.size == 16
        if (ok) padInput.start(a.port, tok)
        val r = JSObject(); r.put("ok", ok); invoke.resolve(r)
    }

    /** Native-only: host rumble (DataMsg::Rumble) for pad `pad`. */
    @Command
    fun padRumble(invoke: Invoke) {
        val a = invoke.parseArgs(PadRumbleArgs::class.java)
        activity.runOnUiThread { padInput.rumble(a.pad, a.large, a.small) }
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /** USB DualSense raw passthrough (Ds5Usb.kt; Rust: ds5_usb.rs). */
    private val ds5Usb by lazy { Ds5Usb(activity, padInput) }

    /** Native-only: open USB DualSenses for raw passthrough + the capture gate (stream on
     *  screen and the window focused; otherwise Rust sends the pads as released). */
    @Command
    fun ds5UsbPoll(invoke: Invoke) {
        val a = invoke.parseArgs(Ds5UsbPollArgs::class.java)
        activity.runOnUiThread {
            val r = JSObject()
            try {
                r.put("pads", ds5Usb.poll(a.fresh))
                r.put("capture", panes.any { it.active } && activity.hasWindowFocus())
                r.put("ok", true)
            } catch (e: Exception) {
                Log.w(TAG, "ds5 usb poll failed: ${e.message}")
                r.put("ok", false)
            }
            invoke.resolve(r)
        }
    }

    /** Native-only: close a pad from ds5UsbPoll (its interface is already handed back). */
    @Command
    fun ds5UsbClose(invoke: Invoke) {
        val a = invoke.parseArgs(Ds5UsbCloseArgs::class.java)
        activity.runOnUiThread {
            ds5Usb.close(a.id, a.failed)
            val r = JSObject(); r.put("ok", true); invoke.resolve(r)
        }
    }

    // ---------------- display refresh vote (1.3) ----------------

    /** Stream fps per slot (0 = none); the display vote follows the highest active one. */
    private val streamFps = IntArray(MAX_PANES)
    private val voteHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private val clearVote = Runnable { applyFrameRateVote() }
    private var appliedModeId = 0

    /**
     * Native-only: the stream on `slot` runs at `fps` — vote for a matching display refresh.
     * Surface.setFrameRate(FIXED_SOURCE) on the pane's SurfaceView (API 30+; on API 31+ with
     * CHANGE_FRAME_RATE_ALWAYS, which also lifts an LTPO panel off its idle rate), and
     * preferredDisplayModeId before API 31 or for a TextureView pane (no own layer to vote
     * with). Mode choice follows Moonlight (Game.prepareDisplayForRendering): the highest
     * same-resolution mode whose rate the fps divides evenly (120 Hz for 60 fps, never a
     * 3:2-judder 90 Hz), else the highest mode. fps 0 drops the vote.
     */
    @Command
    fun setStreamFps(invoke: Invoke) {
        val a = invoke.parseArgs(StreamFpsArgs::class.java)
        streamFps[a.slot.coerceIn(0, MAX_PANES - 1)] = a.fps.coerceAtLeast(0)
        activity.runOnUiThread {
            voteHandler.removeCallbacks(clearVote)
            applyFrameRateVote()
            val r = JSObject(); r.put("ok", true); invoke.resolve(r)
        }
    }

    /** UI thread. */
    private fun applyFrameRateVote() {
        val fps = (0 until MAX_PANES).filter { panes[it].active }.maxOfOrNull { streamFps[it] } ?: 0
        val win = activity.window ?: return
        try {
            val lp = win.attributes
            if (fps <= 0) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M && appliedModeId != 0 && lp.preferredDisplayModeId == appliedModeId) {
                    lp.preferredDisplayModeId = 0
                    win.attributes = lp
                    Log.i(TAG, "refresh vote cleared")
                }
                appliedModeId = 0
                return
            }
            val d = currentDisplay() ?: return
            var desired = fps.toFloat()
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                val modes = sameSizeModes(d)
                val good = modes.filter { Math.round(it.refreshRate) >= fps && Math.round(it.refreshRate) % fps <= 3 }
                val best = good.maxByOrNull { it.refreshRate } ?: modes.maxByOrNull { it.refreshRate } ?: d.mode
                // Report the mode's rate (not the stream fps) so the OS keeps the panel at it:
                // the lowest-latency choice, Moonlight's default (no refresh reduction).
                if (Math.round(best.refreshRate) >= fps) desired = best.refreshRate
                val texture = panes.any { it.active && it.surfaceView is TextureView }
                if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S || texture) {
                    if (lp.preferredDisplayModeId != best.modeId) {
                        lp.preferredDisplayModeId = best.modeId
                        win.attributes = lp
                    }
                    appliedModeId = best.modeId
                }
                Log.i(TAG, "refresh vote: stream $fps fps -> mode ${best.physicalWidth}x${best.physicalHeight}@${best.refreshRate} (frameRate=$desired, texture=$texture)")
            }
            panes.forEach { if (it.active) it.applyFrameRate(desired) }
        } catch (e: Exception) { Log.w(TAG, "refresh vote failed: ${e.message}") }
    }

    /** Connected gamepad/joystick controllers + battery level (0–100, or -1 if
     *  unknown). The Web Gamepad API has no battery; this reads Android's
     *  InputDevice BatteryState (API 31+). Returns a JSON array string in detail:
     *  `[{"name":"…","level":85}]`. */
    @Command
    fun gamepadBattery(invoke: Invoke) {
        val sb = StringBuilder("[")
        var first = true
        try {
            for (id in android.view.InputDevice.getDeviceIds()) {
                val dev = android.view.InputDevice.getDevice(id) ?: continue
                val src = dev.sources
                val isPad = (src and android.view.InputDevice.SOURCE_GAMEPAD) == android.view.InputDevice.SOURCE_GAMEPAD ||
                    (src and android.view.InputDevice.SOURCE_JOYSTICK) == android.view.InputDevice.SOURCE_JOYSTICK
                if (!isPad || dev.isVirtual) continue
                var level = -1
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    try {
                        val bs = dev.batteryState
                        if (bs != null && bs.isPresent) level = (bs.capacity * 100f).toInt()
                    } catch (_: Exception) {}
                }
                val name = (dev.name ?: "Controller").replace("\\", "\\\\").replace("\"", "\\\"")
                if (!first) sb.append(","); first = false
                sb.append("{\"name\":\"").append(name).append("\",\"level\":").append(level).append("}")
            }
            // A USB DualSense claimed for raw passthrough is no InputDevice meanwhile: keep it
            // listed (no "disconnected" toast mid-stream).
            for (n in ds5Usb.names()) {
                val name = n.replace("\\", "\\\\").replace("\"", "\\\"")
                if (!first) sb.append(","); first = false
                sb.append("{\"name\":\"").append(name).append("\",\"level\":-1}")
            }
        } catch (_: Exception) {}
        sb.append("]")
        val r = JSObject(); r.put("ok", true); r.put("detail", sb.toString()); invoke.resolve(r)
    }

    /**
     * A small (96×96, ≤14 KB) JPEG avatar derived from the home-screen wallpaper's
     * dominant COLORS (`WallpaperManager.getWallpaperColors`), base64'd in `detail`.
     *
     * We use the colors, NOT the wallpaper image: reading the image needs
     * READ_EXTERNAL_STORAGE, which is silently auto-denied on Android 13+ targets
     * (no dialog, not even toggleable in Settings), whereas getWallpaperColors needs
     * NO permission and works on every device. The result is a diagonal gradient of
     * the wallpaper's primary→secondary→tertiary colors — a stable, wallpaper-tied
     * identity tile that tracks the user's theme. Falls back to the Pulsar indigo if
     * colors are unavailable. `ok:false` only on unexpected error.
     */
    @Command
    fun getWallpaperAvatar(invoke: Invoke) {
        val r = JSObject()
        try {
            val wm = WallpaperManager.getInstance(activity)
            val wc = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1)
                wm.getWallpaperColors(WallpaperManager.FLAG_SYSTEM) else null
            val c1 = wc?.primaryColor?.toArgb() ?: Color.parseColor("#5B6CF0")
            val c2 = wc?.secondaryColor?.toArgb() ?: c1
            val c3 = wc?.tertiaryColor?.toArgb() ?: c2
            val bmp = gradientBitmap(AVATAR_EDGE, intArrayOf(c1, c2, c3))
            val out = encodeAvatarJpeg(bmp, AVATAR_EDGE, MAX_AVATAR_BYTES)
            if (out != null) {
                r.put("ok", true)
                r.put("detail", Base64.encodeToString(out, Base64.NO_WRAP))
            } else {
                r.put("ok", false); r.put("detail", "")
            }
        } catch (e: Exception) {
            r.put("ok", false); r.put("detail", "")
        }
        invoke.resolve(r)
    }

    /** Render an `edge`×`edge` diagonal gradient square from the given ARGB colors. */
    private fun gradientBitmap(edge: Int, colors: IntArray): Bitmap {
        val bmp = Bitmap.createBitmap(edge, edge, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bmp)
        val cols = if (colors.size >= 2) colors else intArrayOf(colors[0], colors[0])
        val paint = Paint(Paint.ANTI_ALIAS_FLAG)
        paint.shader = LinearGradient(0f, 0f, edge.toFloat(), edge.toFloat(), cols, null, Shader.TileMode.CLAMP)
        canvas.drawRect(0f, 0f, edge.toFloat(), edge.toFloat(), paint)
        return bmp
    }

    /** Center-crop `src` to a square, scale to `edge`px, encode JPEG at descending
     *  quality until the result is ≤ `maxBytes` (matches the desktop wire cap). */
    private fun encodeAvatarJpeg(src: Bitmap, edge: Int, maxBytes: Int): ByteArray? {
        return try {
            val w = src.width.coerceAtLeast(1)
            val h = src.height.coerceAtLeast(1)
            val side = minOf(w, h)
            val x = (w - side) / 2
            val y = (h - side) / 2
            val square = Bitmap.createBitmap(src, x, y, side, side)
            val scaled = Bitmap.createScaledBitmap(square, edge, edge, true)
            var last: ByteArray? = null
            for (q in intArrayOf(80, 60, 40, 25)) {
                val bos = ByteArrayOutputStream()
                scaled.compress(Bitmap.CompressFormat.JPEG, q, bos)
                last = bos.toByteArray()
                if (last.size <= maxBytes) return last
            }
            last
        } catch (e: Exception) { null }
    }

    /**
     * W6-host-notify: post a high-priority heads-up notification for an incoming
     * connection request. The Rust host emits a `session-request` event that shows
     * the in-app approval sheet, but that is invisible when the app is backgrounded
     * or the screen is off — so a host phone sitting idle gave the user NO alert.
     * This fires alongside that event (from `approval_race`); tapping it relaunches
     * the app, where the still-pending approval sheet (30 s window) is visible.
     */
    @Command
    fun notifyRequest(invoke: Invoke) {
        try {
            // In-app approval sheet is visible (app foreground + screen on) → the
            // notification would just duplicate it; skip.
            val pm = activity.getSystemService(android.os.PowerManager::class.java)
            if (appResumed && pm?.isInteractive != false) {
                val r = JSObject(); r.put("ok", true); r.put("detail", "foreground_skip")
                invoke.resolve(r); return
            }
            // Short text (long copy overran the heads-up banner on narrow screens, e.g.
            // the Fold cover display), in the APP's language via NotifI18n.
            val chanName = NotifI18n.t(activity, "chanRequests")
            val title = NotifI18n.t(activity, "reqTitle")
            val text = NotifI18n.t(activity, "reqText")
            val nm = activity.getSystemService(NotificationManager::class.java)
            val chan = "pulsar-request"
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                nm.createNotificationChannel(
                    NotificationChannel(chan, chanName, NotificationManager.IMPORTANCE_HIGH)
                )
            }
            val launch = activity.packageManager
                .getLaunchIntentForPackage(activity.packageName)
                ?.apply { addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP) }
            val pi = PendingIntent.getActivity(
                activity, 0, launch ?: Intent(),
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
            )
            val n = NotificationCompat.Builder(activity, chan)
                .setSmallIcon(activity.applicationInfo.icon)
                .setContentTitle(title)
                .setContentText(text)
                .setPriority(NotificationCompat.PRIORITY_HIGH)
                .setCategory(NotificationCompat.CATEGORY_CALL)
                .setAutoCancel(true)
                .setContentIntent(pi)
                // Live 30s countdown (mirrors the approval sheet's auto-deny window)
                // + auto-dismiss when it expires. `cancelNotifyRequest` removes it
                // sooner when the request is answered.
                .setWhen(System.currentTimeMillis() + 30_000L)
                .setShowWhen(true)
                .setUsesChronometer(true)
                .setChronometerCountDown(true)
                .setTimeoutAfter(30_000L)
                .build()
            nm.notify(REQUEST_NOTIF_ID, n)
            val r = JSObject(); r.put("ok", true); invoke.resolve(r)
        } catch (e: Exception) {
            Log.e(TAG, "notifyRequest failed", e)
            val r = JSObject(); r.put("ok", false); invoke.resolve(r)
        }
    }

    /** Set the app-UI language for notification strings (persisted; services read it too). */
    @Command
    fun setNotifLang(invoke: Invoke) {
        val a = invoke.parseArgs(NotifLangArgs::class.java)
        NotifI18n.setLang(activity, a.lang ?: "")
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /** Dismiss the incoming-request notification (the request was answered or expired). */
    @Command
    fun cancelNotifyRequest(invoke: Invoke) {
        try {
            activity.getSystemService(NotificationManager::class.java).cancel(REQUEST_NOTIF_ID)
        } catch (_: Exception) {}
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /**
     * Ensure the POST_NOTIFICATIONS runtime permission (Android 13+). The manifest
     * declares it, but without the runtime grant `notifyRequest`'s heads-up is
     * silently dropped — so a backgrounded host phone never alerted the user of an
     * incoming connection. Called when the host goes online (the moment notifications
     * become relevant). Resolves ok=true if already granted; otherwise fires the
     * system permission dialog and resolves ok=false (the grant applies from the
     * next request on — no retry loop needed).
     */
    @Command
    fun notifPermission(invoke: Invoke) {
        val granted = Build.VERSION.SDK_INT < 33 ||
            ContextCompat.checkSelfPermission(activity, Manifest.permission.POST_NOTIFICATIONS) ==
                PackageManager.PERMISSION_GRANTED
        if (!granted) {
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                NOTIF_PERM_CODE
            )
        }
        val r = JSObject(); r.put("ok", granted); invoke.resolve(r)
    }

    // ---- W4-mic commands --------------------------------------------------------

    // ---------------- voice calls (CallAudio.kt; called from Rust `call.rs`) ----------------

    @Command
    fun voiceFeed(invoke: Invoke) {
        val args = invoke.parseArgs(VoiceFeedArgs::class.java)
        val pcm = args.data?.let { Base64.decode(it, Base64.DEFAULT) } ?: ByteArray(0)
        CallAudio.voiceFeed(pcm)
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    @Command
    fun voiceStop(invoke: Invoke) {
        CallAudio.voiceStop()
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    @Command
    fun ringStart(invoke: Invoke) {
        val args = invoke.parseArgs(RingStartArgs::class.java)
        val pcm = args.data?.let { Base64.decode(it, Base64.DEFAULT) } ?: ByteArray(0)
        CallAudio.ringStart(activity.applicationContext, pcm, args.system)
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    @Command
    fun ringStop(invoke: Invoke) {
        CallAudio.ringStop(activity.applicationContext)
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    @Command
    fun callNotify(invoke: Invoke) {
        val args = invoke.parseArgs(CallNotifyArgs::class.java)
        CallAudio.notifyIncoming(activity.applicationContext, args.title)
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    @Command
    fun callService(invoke: Invoke) {
        val args = invoke.parseArgs(CallServiceArgs::class.java)
        if (args.on) {
            // A microphone service may only start with the permission granted (Android 14+):
            // ask now (the user just started / answered a call on screen); the call layer asks
            // again once frames are missing, by then the permission is there.
            if (ContextCompat.checkSelfPermission(activity, Manifest.permission.RECORD_AUDIO)
                != PackageManager.PERMISSION_GRANTED
            ) {
                ActivityCompat.requestPermissions(activity, arrayOf(Manifest.permission.RECORD_AUDIO), MIC_PERM_CODE)
            } else {
                CallService.start(activity.applicationContext)
            }
        } else {
            CallService.stop(activity.applicationContext)
        }
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    @Command
    fun callNotifyClear(invoke: Invoke) {
        CallAudio.notifyClear(activity.applicationContext)
        val r = JSObject(); r.put("ok", true); invoke.resolve(r)
    }

    /**
     * Start capturing microphone audio.
     *
     * Uses `MediaRecorder.AudioSource.VOICE_COMMUNICATION` (enables AEC + NS on
     * most Android hardware), 48 kHz, mono, PCM 16-bit — interoperable with the
     * desktop host's `paplay`/`aplay` pipeline that expects raw s16le from
     * `DataMsg::Audio`.
     *
     * Frame size = 20 ms = 960 samples × 2 bytes = 1920 bytes.
     *
     * The command first checks / requests `RECORD_AUDIO` at runtime (Android 6+).
     * If permission is already granted it starts immediately; otherwise it fires
     * the runtime request and resolves `ok: false, detail: "permission_requested"` —
     * the JS layer listens for the result and calls `micStart` again once granted.
     *
     * Frames are pushed into `micBuffer`. The W4-rust-client `mic_start` Tauri
     * command drains the buffer in a tokio task and forwards them as
     * `DataMsg::Audio` (~20 ms each). `micStop` sets `micRunning = false` which
     * causes the capture thread to exit, then clears the buffer.
     */
    @Command
    fun micStart(invoke: Invoke) {
        // Runtime permission check (Android 6+ / API 23)
        if (ContextCompat.checkSelfPermission(activity, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.RECORD_AUDIO),
                MIC_PERM_CODE
            )
            val r = JSObject()
            r.put("ok", false)
            r.put("detail", "permission_requested")
            invoke.resolve(r)
            return
        }

        if (micRunning.get()) {
            val r = JSObject(); r.put("ok", true); r.put("detail", "already_running"); invoke.resolve(r); return
        }

        // AudioRecord parameters: VOICE_COMMUNICATION source enables hardware AEC/NS
        val sampleRate = 48000
        val channelConfig = AudioFormat.CHANNEL_IN_MONO
        val encoding = AudioFormat.ENCODING_PCM_16BIT
        val frameBytes = 1920 // 20 ms at 48k mono s16le: 960 samples × 2 bytes
        val minBuf = AudioRecord.getMinBufferSize(sampleRate, channelConfig, encoding)
        if (minBuf == AudioRecord.ERROR || minBuf == AudioRecord.ERROR_BAD_VALUE) {
            invoke.reject("AudioRecord not available on this device"); return
        }
        val bufSize = maxOf(minBuf, frameBytes * 4)

        val rec = try {
            AudioRecord(
                MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                sampleRate,
                channelConfig,
                encoding,
                bufSize
            )
        } catch (e: SecurityException) {
            invoke.reject("mic permission denied: ${e.message}"); return
        } catch (e: Exception) {
            invoke.reject("AudioRecord init failed: ${e.message}"); return
        }

        if (rec.state != AudioRecord.STATE_INITIALIZED) {
            rec.release()
            invoke.reject("AudioRecord failed to initialize"); return
        }

        micBuffer.clear()
        micRunning.set(true)
        rec.startRecording()

        micThread = Thread {
            val buf = ByteArray(frameBytes)
            Log.i(TAG, "mic capture started: 48k mono s16le frameBytes=$frameBytes")
            try {
                while (micRunning.get()) {
                    var read = 0
                    while (read < frameBytes && micRunning.get()) {
                        val n = rec.read(buf, read, frameBytes - read)
                        if (n < 0) { micRunning.set(false); break }
                        read += n
                    }
                    if (read > 0) {
                        val frame = buf.copyOf(read)
                        // Offer without blocking — drop oldest if buffer is full
                        if (!micBuffer.offer(frame)) {
                            micBuffer.poll()
                            micBuffer.offer(frame)
                        }
                    }
                }
            } catch (e: Exception) {
                Log.e(TAG, "mic capture error", e)
            } finally {
                try { rec.stop() } catch (_: Exception) {}
                rec.release()
                Log.i(TAG, "mic capture stopped")
            }
        }.also { it.isDaemon = true; it.name = "pulsar-mic-capture"; it.start() }

        val r = JSObject(); r.put("ok", true); r.put("detail", "mic_started"); invoke.resolve(r)
    }

    /**
     * Stop the AudioRecord capture loop and clear any buffered PCM frames.
     * After this returns the Rust `mic_stop` command sends `DataMsg::AudioEnd`.
     */
    @Command
    fun micStop(invoke: Invoke) {
        micRunning.set(false)
        micThread?.interrupt()
        micThread = null
        micBuffer.clear()
        Log.i(TAG, "micStop called")
        val r = JSObject(); r.put("ok", true); r.put("detail", "mic_stopped"); invoke.resolve(r)
    }

    /**
     * Poll one PCM frame from the mic buffer (non-blocking).
     * Returns `{ ok: true, data: "<base64>" }` when a frame is available,
     * or `{ ok: false }` when the buffer is empty. The W4-rust-client mic loop
     * calls this in a tight poll (with a small sleep) to drain PCM and forward
     * it as `DataMsg::Audio` frames to the host.
     *
     * NOTE: This command is a native-only bridge (called from Rust via the Tauri
     * plugin handle, not from JS). It is NOT registered in `lib.rs`'s
     * `generate_handler!` and NOT in `permissions/default.toml`. Only
     * `PulsarVideo<R>.poll_mic_frame()` in `mobile.rs` calls it.
     */
    @Command
    fun pollMicFrame(invoke: Invoke) {
        val frame = micBuffer.poll()
        val r = JSObject()
        if (frame != null) {
            r.put("ok", true)
            r.put("data", Base64.encodeToString(frame, Base64.NO_WRAP))
        } else {
            r.put("ok", false)
        }
        invoke.resolve(r)
    }

    // ---- W5-native commands --------------------------------------------------------

    /**
     * W5-native: Position the active panes in a named layout.
     *
     * layout:
     *   "single"     – slot 0 fullscreen (default)
     *   "left-right" – slot 0 left half, slot 1 right half (landscape split)
     *   "top-bottom" – slot 0 top half, slot 1 bottom half (portrait split)
     *   "quad"       – slots 0-3 as 2x2 grid (top-left, top-right, bottom-left, bottom-right)
     *
     * Native-only bridge — not a JS command. Called from Rust `position_panes`.
     */
    @Command
    fun positionPanes(invoke: Invoke) {
        val args = invoke.parseArgs(PositionPanesArgs::class.java)
        val layout = when (args.layout) {
            "left-right", "top-bottom", "quad" -> args.layout
            else -> "single"
        }
        activity.runOnUiThread {
            currentLayout = layout
            relayout()
            val r = JSObject(); r.put("ok", true); r.put("layout", layout); invoke.resolve(r)
        }
    }

    /**
     * W5-native: Probe the device's MediaCodecList and return the supported video
     * decoder MIME types (for `host_codecs` command in the W5-rust-host lane).
     *
     * Returns { codecs: ["h265", "h264", "av1"] } filtered to the types Pulsar
     * actually supports, in preference order (best-quality first).
     *
     * Native-only bridge — not a JS command.
     */
    @Command
    fun enumerateDecoders(invoke: Invoke) {
        val supported = mutableSetOf<String>()
        try {
            val list = MediaCodecList(MediaCodecList.REGULAR_CODECS)
            for (info in list.codecInfos) {
                if (info.isEncoder) continue
                for (mime in info.supportedTypes) {
                    when (mime.lowercase()) {
                        "video/hevc" -> supported.add("h265")
                        "video/avc"  -> supported.add("h264")
                        "video/av01" -> supported.add("av1")
                        "video/av1"  -> supported.add("av1")
                        else -> {}
                    }
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "enumerateDecoders error", e)
        }
        // Return in preference order: h265 > h264 > av1
        val ordered = listOf("h265", "h264", "av1").filter { it in supported }
        val arr = JSArray()
        ordered.forEach { arr.put(it) }
        val r = JSObject(); r.put("ok", true); r.put("codecs", arr); invoke.resolve(r)
    }

    /**
     * W5-native: Set or clear HDR rendering for a slot's SurfaceView.
     *
     * mode: "sdr" (default), "hdr10", "hlg"
     *
     * On API 33+ sets the DataSpace on the Surface via SurfaceHolder; also sets
     * COLOR_MODE on the SurfaceView (API 26+). Falls back gracefully on older APIs.
     *
     * Native-only bridge — not a JS command.
     */
    @Command
    fun setHdrMode(invoke: Invoke) {
        val args = invoke.parseArgs(SetHdrModeArgs::class.java)
        val slotIdx = args.slot.coerceIn(0, MAX_PANES - 1)
        val mode = when (args.mode) { "hdr10", "hlg" -> args.mode; else -> "sdr" }
        activity.runOnUiThread {
            val pane = panes[slotIdx]
            pane.setHdrMode(mode)
            val r = JSObject(); r.put("ok", true); r.put("slot", slotIdx); r.put("mode", mode)
            invoke.resolve(r)
        }
    }

    private fun startCapture() {
        val proj = projection ?: return
        // A re-stream (the desktop's adaptive re-request) calls this again mid-session. We
        // capture at native res so the running encoder's GEOMETRY is still correct — KEEP it
        // (tearing it down + recreating glitched/froze the capture). But the BITRATE must be
        // applied live: the desktop's adaptive-bitrate loop steps the request down under
        // packet loss, and ignoring it here meant the phone kept blasting the original
        // bitrate forever → sustained 20-40% loss, corruption, stall spam (the ABR steps
        // were visible in the desktop log while the phone logged "re-stream ignored").
        // Use the REAL display size (not the activity's metrics): while hosting the app is
        // backgrounded / may be orientation-locked, but MediaProjection mirrors the physical
        // display's CURRENT rotation — so the encoder must match that, not the app's frame.
        val (rw, rh) = realDisplaySize()
        // The client's size / fps / bit rate, up to what the screen and the encoder can do
        // (HostEncoder.plan). Was: always the native screen capped at 1280 px, 30 fps and
        // 8 Mbit/s whatever the client asked — the software-encoder limits, which plan()
        // still applies when the phone has no hardware encoder for the codec.
        val plan = HostEncoder.plan(hMime, rw, rh, displayRefreshHz(), hW, hH, hFps, hKbps)
        val running = hostEncoder
        if (running != null) {
            // A re-stream mid-session (the client's ABR, or a pick in its session menu). Like
            // the desktop host: a bitrate-only change is applied live (no restart, no
            // keyframe glitch); a new codec / size / fps rebuilds the encoder on the same
            // VirtualDisplay (Android 14+ refuses a second createVirtualDisplay).
            // A plan the encoder already refused (it then runs at the safe fallback) is not
            // retried on every ABR step: each retry is up to four failed configures.
            val same = running.mime == hMime && running.streamWidth == plan.w && running.streamHeight == plan.h && running.fps == plan.fps
            if (same || plan.copy(bps = 0) == refusedPlan) {
                Log.i(TAG, "startCapture: already running — re-stream bitrate ${plan.bps / 1000}k live (recovery=$hRecovery kept: GOP can't change live)")
                running.setBitrate(plan.bps)
            } else {
                Log.i(TAG, "startCapture: re-stream ${running.mime} ${running.streamWidth}x${running.streamHeight}@${running.fps} → $hMime ${plan.w}x${plan.h}@${plan.fps} ${plan.bps / 1000}k")
                if (running.retune(hMime, plan.name, plan.w, plan.h, plan.fps, plan.bps)) {
                    refusedPlan = null
                } else {
                    refusedPlan = plan.copy(bps = 0)
                    running.setBitrate(plan.bps)
                }
            }
            lastCaptureDims = Pair(rw, rh)
            return
        }
        val dm = activity.resources.displayMetrics
        Log.i(TAG, "startCapture ${rw}x${rh} → ${plan.w}x${plan.h}@${plan.fps} ${plan.bps / 1000}k mime=$hMime enc=${plan.name} hw=${plan.hardware} (asked ${hW}x${hH}@$hFps ${hKbps}k)")
        refusedPlan = null
        val enc = try {
            HostEncoder(proj, hMime, plan.w, plan.h, plan.fps, plan.bps, dm.densityDpi, hPort, hAudioPort, hRecovery, plan.name).also { startOrRelease(it) }
        } catch (e: Exception) {
            refusedPlan = plan.copy(bps = 0)
            // An encoder that lists a size / rate it then refuses: retry at the limits the
            // host always used (H.264 is what the client has a decoder for in any case).
            Log.w(TAG, "encoder at the requested size failed (${e.message}); retrying at the safe defaults")
            var w = rw; var h = rh
            if (maxOf(w, h) > 1280) { val s = 1280.0 / maxOf(w, h); w = (w * s).toInt(); h = (h * s).toInt() }
            w = w and 1.inv(); h = h and 1.inv()
            HostEncoder(proj, hMime, w, h, minOf(plan.fps, 30), minOf(plan.bps, 8_000_000), dm.densityDpi, hPort, hAudioPort, hRecovery, plan.name).also { startOrRelease(it) }
        }
        hostEncoder = enc
        lastCaptureDims = Pair(rw, rh)
    }

    /** Start [enc]; on failure release what it built (its encoder) before rethrowing. */
    private fun startOrRelease(enc: HostEncoder) {
        try { enc.start() } catch (e: Exception) { enc.stop(); throw e }
    }

    /** The panel's current refresh rate (Hz, rounded), 0 when unknown. The stream cannot
     *  have more frames than the panel composes. */
    private fun displayRefreshHz(): Int = try {
        val disp = (activity.getSystemService(Context.DISPLAY_SERVICE) as android.hardware.display.DisplayManager)
            .getDisplay(android.view.Display.DEFAULT_DISPLAY)
        Math.round(disp.refreshRate)
    } catch (_: Exception) { 0 }

    /**
     * Mobile host: what this phone can stream (Rust `host_encoder_caps`, sent to the client as
     * StreamCaps): `codecs` = the encodable codecs best first (HostEncoder.probeCodecs), plus
     * the screen's real size and refresh rate. Native-only.
     */
    @Command
    fun hostEncoderCaps(invoke: Invoke) {
        val r = JSObject()
        try {
            val arr = JSArray()
            HostEncoder.probeCodecs().forEach { arr.put(it) }
            val (w, h) = realDisplaySize()
            r.put("ok", true); r.put("codecs", arr)
            r.put("width", w); r.put("height", h); r.put("refreshHz", displayRefreshHz())
        } catch (e: Exception) {
            Log.w(TAG, "hostEncoderCaps failed", e)
            r.put("ok", false)
        }
        invoke.resolve(r)
    }

    /** The physical display's CURRENT size (accounts for rotation), independent of the
     *  (possibly orientation-locked / backgrounded) host activity's own metrics. */
    private fun realDisplaySize(): Pair<Int, Int> {
        return try {
            val disp = (activity.getSystemService(Context.DISPLAY_SERVICE)
                as android.hardware.display.DisplayManager)
                .getDisplay(android.view.Display.DEFAULT_DISPLAY)
            val pt = android.graphics.Point()
            @Suppress("DEPRECATION") disp.getRealSize(pt)
            if (pt.x > 0 && pt.y > 0) Pair(pt.x, pt.y)
            else { val dm = activity.resources.displayMetrics; Pair(dm.widthPixels, dm.heightPixels) }
        } catch (_: Exception) {
            val dm = activity.resources.displayMetrics
            Pair(dm.widthPixels, dm.heightPixels)
        }
    }

    // ── Rotation / display-size change → re-encode ─────────────────────────────
    // The encoder + VirtualDisplay are fixed at the dims captured when the host started.
    // When the display's real size changes — rotation, but ALSO a foldable folding or
    // unfolding — MediaProjection mirrors the new-size display into the fixed surface →
    // the client sees a squished frame that never rescales (the stream dims never change,
    // so the client can't correct it). Watch for ANY real-size change and rebuild the
    // encoder at the new native dims: the fresh SPS carries the new size, the client's
    // decoder reconfigures + re-aspects. Brief (~200ms) freeze during the swap is fine.
    private var displayListener: android.hardware.display.DisplayManager.DisplayListener? = null
    private var lastCaptureDims: Pair<Int, Int>? = null
    /** The stream plan (bit rate zeroed) the running encoder refused to start or rebuild at;
     *  a re-stream asking for it again only changes the bit rate. */
    private var refusedPlan: HostEncoder.Companion.Plan? = null
    private val displayCheckHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private var recheckQueued = false

    /** Compare the DEFAULT display's current real size to what we're encoding; restart on drift. */
    private fun maybeRestartOnResize() {
        if (hostEncoder == null) return
        val (rw, rh) = realDisplaySize()
        val last = lastCaptureDims
        if (last != null && (rw != last.first || rh != last.second)) {
            Log.i(TAG, "display size ${last.first}x${last.second} → ${rw}x${rh}: restart capture")
            restartCapture()
        }
    }

    private fun registerRotationListener() {
        if (displayListener != null) return
        val dmgr = activity.getSystemService(Context.DISPLAY_SERVICE)
            as android.hardware.display.DisplayManager
        val l = object : android.hardware.display.DisplayManager.DisplayListener {
            override fun onDisplayAdded(id: Int) {}
            override fun onDisplayRemoved(id: Int) {}
            override fun onDisplayChanged(id: Int) {
                if (hostEncoder == null) return
                Log.i(TAG, "onDisplayChanged id=$id last=$lastCaptureDims")
                // Don't filter on the event's display id: foldables (e.g. Samsung) keep TWO
                // internal logical displays (cover + inner) and a rotation while unfolded can
                // report against the inner display's id, not DEFAULT_DISPLAY. What we act on
                // is always the DEFAULT display's CURRENT real size, whoever the event names.
                maybeRestartOnResize()
                // Re-check shortly after: on some devices the changed event fires before
                // getRealSize reflects the new size (fold transition / rotation settling).
                if (!recheckQueued) {
                    recheckQueued = true
                    displayCheckHandler.postDelayed({
                        recheckQueued = false
                        maybeRestartOnResize()
                    }, 500L)
                }
            }
        }
        dmgr.registerDisplayListener(l, displayCheckHandler)
        displayListener = l
    }

    private fun unregisterRotationListener() {
        val l = displayListener ?: return
        displayListener = null
        lastCaptureDims = null
        try {
            val dmgr = activity.getSystemService(Context.DISPLAY_SERVICE)
                as android.hardware.display.DisplayManager
            dmgr.unregisterDisplayListener(l)
        } catch (_: Exception) {}
    }

    private fun restartCapture() {
        activity.runOnUiThread {
            val enc = hostEncoder ?: return@runOnUiThread
            // Recompute encode dims from the CURRENT (rotated) real display, same as
            // startCapture, then reconfigure the running encoder in place. We must NOT
            // stop()+startCapture(): that would call MediaProjection.createVirtualDisplay a
            // 2nd time, which Android 14+ rejects with SecurityException. reconfigure()
            // repoints the existing VirtualDisplay at a fresh encoder instead.
            val (rw, rh) = realDisplaySize()
            // Remap the virtual cursor into the new coordinate space (rotation OR fold/unfold
            // resize). Without this the stored px position (old space) survives into the new
            // one — e.g. y=1007 on a now-904-px-tall screen — so the overlay sat off-screen
            // and gestures injected outside the visible area until the next absolute move
            // re-seeded it. Scale from the ACTUAL previous dims, not an assumed transpose.
            val old = lastCaptureDims
            if (cursorSeeded && rw > 0 && rh > 0 && old != null && old.first > 0 && old.second > 0) {
                cursorX = (cursorX / old.first * rw).coerceIn(0f, rw - 1f)
                cursorY = (cursorY / old.second * rh).coerceIn(0f, rh - 1f)
                moveCursor()
            }
            // Same fit as startCapture: the client's box, oriented to the new screen.
            val plan = HostEncoder.plan(enc.mime, rw, rh, displayRefreshHz(), hW, hH, hFps, hKbps)
            enc.reconfigure(plan.w, plan.h)
            lastCaptureDims = Pair(rw, rh)
        }
    }

    // ---------------- layout ----------------

    private fun ensureWebViewTransparent(): ViewGroup? {
        val wv = webView ?: return null
        val parent = wv.parent as? ViewGroup ?: return null
        wv.setBackgroundColor(Color.TRANSPARENT)
        return parent
    }

    /**
     * W5-native: Position panes according to [currentLayout].
     *
     * "single"     – slot 0 fullscreen.
     * "left-right" – slot 0 left half / slot 1 right half (landscape gravity).
     * "top-bottom" – slot 0 top half / slot 1 bottom half (portrait gravity; legacy split).
     * "quad"       – 2x2 grid for slots 0-3 (top-left, top-right, bottom-left, bottom-right).
     *
     * The previous behaviour (stacked halves when ≥2 panes were live) is retained as
     * "top-bottom" fallback so existing callers that never set a layout keep working.
     */
    private fun relayout() {
        val parent = (webView?.parent as? ViewGroup) ?: return
        val live = panes.filter { it.surfaceView != null }

        // Determine effective layout: a single live pane always renders fullscreen.
        // With >=2 live panes honour an explicitly-set layout, but when none was ever
        // set (currentLayout still "single" — position_panes has no wired caller yet),
        // fall back to a stacked top/bottom split so the panes never render fullscreen-
        // overlapping (restores the documented pre-W5 behaviour). The window-level touch
        // router (app.js norm()) maps top/bottom halves to match this fallback.
        val effectiveLayout = when {
            live.size <= 1            -> "single"
            currentLayout == "single" -> "top-bottom"
            else                      -> currentLayout
        }

        for (p in panes) {
            val sv = p.surfaceView ?: continue
            val lp: FrameLayout.LayoutParams = when (effectiveLayout) {
                "left-right" -> {
                    // Slot 0 → left half, slot 1 → right half; extras fill right
                    val half = parent.width / 2
                    when (p.slot) {
                        0 -> FrameLayout.LayoutParams(half, ViewGroup.LayoutParams.MATCH_PARENT)
                            .also { it.gravity = Gravity.START or Gravity.TOP }
                        else -> FrameLayout.LayoutParams(half, ViewGroup.LayoutParams.MATCH_PARENT)
                            .also { it.gravity = Gravity.END or Gravity.TOP }
                    }
                }
                "quad" -> {
                    // 2×2 grid: slot % 2 = column (0=left,1=right), slot / 2 = row (0=top,1=bottom)
                    val hw = parent.width / 2
                    val hh = parent.height / 2
                    val col = p.slot % 2
                    val row = p.slot / 2
                    val hGrav = if (col == 0) Gravity.START else Gravity.END
                    val vGrav = if (row == 0) Gravity.TOP else Gravity.BOTTOM
                    FrameLayout.LayoutParams(hw, hh).also { it.gravity = hGrav or vGrav }
                }
                "top-bottom" -> {
                    // Slot 0 → top half, slot 1 → bottom half (legacy stacked split)
                    val half = parent.height / 2
                    when (p.slot) {
                        0 -> FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, half)
                            .also { it.gravity = Gravity.TOP }
                        else -> FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, half)
                            .also { it.gravity = Gravity.BOTTOM }
                    }
                }
                else -> {
                    // "single" — fullscreen
                    FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT
                    ).also { it.gravity = Gravity.CENTER }
                }
            }
            sv.layoutParams = lp
        }

        splitMode = effectiveLayout != "single"
        // Single-pane: recompute the aspect-fit rect for the new geometry (e.g. rotation).
        // A live pinch-zoom is re-applied by JS on the next gesture / `video-size` event.
        if (!splitMode) live.firstOrNull()?.let { p ->
            p.lastFormat?.let { p.applyAspect(it) }
        }
    }

    private var splitMode = false

    // ---------------- foreground service (M6) ----------------

    // Perf locks: keep the WiFi radio in low-latency mode (no power-save parking, which
    // causes ~100-300ms random latency spikes during a session) + the screen on.
    //
    // No PARTIAL_WAKE_LOCK: it used to be requested here but always threw (WAKE_LOCK was not
    // declared), and with WAKE_LOCK declared it would keep the CPU and the stream running with
    // no limit after the power button turns the screen off — the overnight case the desktop
    // client ends via power_watch, which mobile has no equivalent of yet. StreamService (an
    // FGS) and audio playback already keep a viewed session running.
    private var wifiLock: WifiManager.WifiLock? = null

    private fun acquirePerfLocks() {
        // Each lock on its own: one failing must not skip the other — above all not
        // KEEP_SCREEN_ON, without which the screen times out mid-session (a pad-only or
        // watch-only session gets no touches). The Wi-Fi lock is newly ACTIVE now that
        // WAKE_LOCK is declared (it always threw before): device-test it.
        try {
            if (wifiLock == null) {
                val wm = activity.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                val mode = if (Build.VERSION.SDK_INT >= 29) WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                           else @Suppress("DEPRECATION") WifiManager.WIFI_MODE_FULL_HIGH_PERF
                wifiLock = wm.createWifiLock(mode, "pulsar:stream").apply { setReferenceCounted(false); acquire() }
            }
        } catch (e: Exception) { wifiLock = null; Log.w(TAG, "wifi low-latency lock failed: ${e.message}") }
        // KEEP_SCREEN_ON is REQUIRED for WIFI_MODE_FULL_LOW_LATENCY to stay engaged
        // (it silently disengages when the screen dims → power-save spikes return).
        // SustainedPerformanceMode caps peak clocks slightly to avoid the thermal
        // cliff on long 120fps sessions. Both are window calls (we're on the UI thread).
        try {
            activity.window.addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) activity.window.setSustainedPerformanceMode(true)
        } catch (e: Exception) { Log.w(TAG, "screen-on flag failed: ${e.message}") }
        Log.i(TAG, "perf locks: wifi=${wifiLock != null} + screen-on + sustained")
    }

    // Host keep-awake: a screen wake lock while this phone streams its screen. The app is in
    // the background then (the remote user drives other apps), so the window flag above does
    // not apply; without it the phone's screen times out and locks mid-session (no local
    // touches reset the timer) and the client sees the lock screen. A DIM lock: the backlight may dim, the captured
    // pixels do not. It only holds the IDLE timeout: the power button still turns the screen off.
    private var hostScreenLock: PowerManager.WakeLock? = null

    private fun acquireHostScreenLock() {
        if (hostScreenLock != null) return
        try {
            val pm = activity.getSystemService(Context.POWER_SERVICE) as PowerManager
            @Suppress("DEPRECATION") val dim = PowerManager.SCREEN_DIM_WAKE_LOCK
            hostScreenLock = pm.newWakeLock(dim, "pulsar:host").apply { setReferenceCounted(false); acquire() }
            Log.i(TAG, "host keep-awake: screen wake lock held")
        } catch (e: Exception) { hostScreenLock = null; Log.w(TAG, "host screen wake lock failed: ${e.message}") }
    }

    private fun releaseHostScreenLock() {
        try { hostScreenLock?.let { if (it.isHeld) it.release() } } catch (_: Exception) {}
        hostScreenLock = null
    }

    private fun releasePerfLocks() {
        try { wifiLock?.let { if (it.isHeld) it.release() } } catch (_: Exception) {}
        try {
            activity.window.clearFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) activity.window.setSustainedPerformanceMode(false)
        } catch (_: Exception) {}
        wifiLock = null
    }

    private fun startStreamService() {
        acquirePerfLocks()
        setImmersive(true)
        val svc = Intent(activity, StreamService::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) activity.startForegroundService(svc)
        else activity.startService(svc)
    }

    private fun stopStreamService() {
        releasePerfLocks()
        setImmersive(false)
        activity.stopService(Intent(activity, StreamService::class.java))
    }

    // ---------------- immersive fullscreen (client stream) ----------------

    // Status + navigation bars hidden while a stream is on screen (Moonlight-style); a swipe
    // from the edge shows them transiently and they hide again by themselves. The app is
    // already edge-to-edge, so the panes' layout does not change. Restored when the last
    // stream stops — delayed, so a restream (stopStream + startStream) does not flash them.
    private var immersive = false
    private val immersiveHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private val showSystemBars = Runnable { applyImmersive(false) }

    /** UI thread. */
    private fun setImmersive(on: Boolean) {
        immersiveHandler.removeCallbacks(showSystemBars)
        if (on) applyImmersive(true) else if (immersive) immersiveHandler.postDelayed(showSystemBars, 800L)
    }

    /** UI thread. */
    private fun applyImmersive(on: Boolean) {
        immersive = on
        try {
            val c = WindowCompat.getInsetsController(activity.window, activity.window.decorView)
            if (on) {
                c.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                c.hide(WindowInsetsCompat.Type.systemBars())
            } else {
                c.show(WindowInsetsCompat.Type.systemBars())
            }
        } catch (e: Exception) { Log.w(TAG, "immersive($on) failed: ${e.message}") }
    }

    // ---------------- audio (M5) ----------------

    private fun configureAudioLocked() {
        val fmt = MediaFormat.createAudioFormat("audio/opus", 48000, 2)
        fmt.setByteBuffer("csd-0", ByteBuffer.wrap(OPUS_HEAD))
        fmt.setByteBuffer("csd-1", ByteBuffer.wrap(leLong(80_000_000L)))
        fmt.setByteBuffer("csd-2", ByteBuffer.wrap(leLong(80_000_000L)))
        val codec = MediaCodec.createDecoderByType("audio/opus")
        try {
            codec.configure(fmt, null, null, 0)
            codec.start()
        } catch (e: Exception) {
            // Never leak a created-but-unassigned codec instance — under a repeating
            // configure failure that leak accumulates one dead codec2 instance per packet
            // and eventually starves the VIDEO decoder's own create/configure.
            try { codec.release() } catch (_: Exception) {}
            throw e
        }
        audioCodec = codec
        ensurePlayoutLocked()
        audioConfigured = true
        Log.i(TAG, "audio decoder configured: opus 48000/2")
    }

    /**
     * The playout (AudioTrack + the desktop's queue steering, see [AudioPlayout]). It replaces
     * the old fixed ~100 ms AudioTrack buffer written non-blocking with no steering: the queue
     * now sits near a 15 ms margin that grows only on a dry queue (up to 120 ms).
     */
    private fun ensurePlayoutLocked(): AudioPlayout =
        audioPlayout ?: AudioPlayout.open(activity, audioGain).also { audioPlayout = it }

    /** One uncompressed L16 payload: 16-bit big-endian interleaved stereo. */
    private fun playL16Locked(pkt: ByteArray) {
        val shorts = pkt.size / 2 / 2 * 2
        if (shorts == 0) return
        if (audioPcm.size < shorts) audioPcm = ShortArray(shorts)
        ByteBuffer.wrap(pkt, 0, shorts * 2).order(java.nio.ByteOrder.BIG_ENDIAN).asShortBuffer().get(audioPcm, 0, shorts)
        ensurePlayoutLocked().push(audioPcm, shorts / 2, true)
    }

    private fun feedAudioPacketLocked(opus: ByteArray) {
        val codec = audioCodec ?: return
        val inIdx = codec.dequeueInputBuffer(5000)
        if (inIdx >= 0) {
            val buf = codec.getInputBuffer(inIdx)!!
            buf.clear()
            if (opus.size > buf.remaining()) {
                // Never BufferOverflow into the catch path — an oversized "packet" is
                // garbage (real 10 ms opus is a few hundred bytes); drop it, keep the codec.
                codec.queueInputBuffer(inIdx, 0, 0, 0, 0)
                return
            }
            buf.put(opus)
            codec.queueInputBuffer(inIdx, 0, opus.size, audioPtsUs, 0)
            // ~10 ms/packet (host encodes frame_duration=10). The exact value is
            // immaterial to MODE_STREAM playback rate — it only has to advance
            // monotonically so the decoder emits output past the pre-skip window.
            audioPtsUs += 10_000L
        }
        val info = MediaCodec.BufferInfo()
        while (true) {
            val outIdx = codec.dequeueOutputBuffer(info, 0)
            if (outIdx < 0) break
            if (info.size > 0) {
                val out = codec.getOutputBuffer(outIdx)!!
                // 16-bit native-order PCM, interleaved stereo. The playout writes it
                // non-blocking (this runs on the plugin-invoke thread) and bounds the queue
                // itself: a post-hiccup burst is flushed and re-buffered, never played late.
                val shorts = info.size / 2 / 2 * 2
                if (audioPcm.size < shorts) audioPcm = ShortArray(shorts)
                out.position(info.offset); out.limit(info.offset + shorts * 2)
                out.order(java.nio.ByteOrder.nativeOrder()).asShortBuffer().get(audioPcm, 0, shorts)
                audioPlayout?.push(audioPcm, shorts / 2, false)
            }
            codec.releaseOutputBuffer(outIdx, false)
        }
    }

    private fun releaseAudio() {
        synchronized(audioLock) {
            releaseAudioLocked()
            // Session teardown: a fresh session starts with audio re-enabled.
            audioDisabled = false; audioRebuilds = 0; audioRebuildWinMs = 0; audioErrs = 0
        }
    }

    /** Caller must hold [audioLock]. */
    private fun releaseAudioLocked() {
        try { audioCodec?.stop() } catch (_: Exception) {}
        try { audioCodec?.release() } catch (_: Exception) {}
        audioPlayout?.release()
        audioCodec = null; audioPlayout = null; audioConfigured = false
        audioPtsUs = 0L
    }

    private fun leLong(v: Long): ByteArray {
        val b = ByteArray(8)
        for (i in 0..7) b[i] = ((v shr (8 * i)) and 0xFF).toByte()
        return b
    }

    private val OPUS_HEAD = byteArrayOf(
        0x4F, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64,
        1, 2, 0x00, 0x0F, 0x80.toByte(), 0xBB.toByte(), 0x00, 0x00, 0x00, 0x00, 0x00
    )

    // ---------------- SPS parsing (real stream dimensions) ----------------

    /** Minimal RBSP bit reader (strips emulation-prevention 00 00 03 bytes). */
    private class BitReader(data: ByteArray, skipBytes: Int) {
        private val rbsp: ByteArray
        private var bit = 0
        init {
            val out = ByteArray(maxOf(0, data.size - skipBytes))
            var n = 0; var zeros = 0; var i = skipBytes
            while (i < data.size) {
                val b = data[i]
                if (zeros >= 2 && b.toInt() == 3) { zeros = 0; i++; continue }
                zeros = if (b.toInt() == 0) zeros + 1 else 0
                out[n++] = b; i++
            }
            rbsp = out.copyOf(n)
        }
        private fun bitAt(p: Int): Int {
            val idx = p ushr 3
            if (idx >= rbsp.size) throw IllegalStateException("sps eof")
            return (rbsp[idx].toInt() shr (7 - (p and 7))) and 1
        }
        fun u(n: Int): Int { var v = 0; repeat(n) { v = (v shl 1) or bitAt(bit++) }; return v }
        fun ue(): Int {
            var zeros = 0
            while (bitAt(bit) == 0) { bit++; zeros++; if (zeros > 31) throw IllegalStateException("bad ue") }
            bit++
            var v = 0; repeat(zeros) { v = (v shl 1) or bitAt(bit++) }
            return (1 shl zeros) - 1 + v
        }
        fun se(): Int { val k = ue(); return if (k and 1 == 0) -(k shr 1) else (k + 1) shr 1 }
    }

    /** pic_width/height_in_luma_samples from a raw HEVC SPS NAL (2-byte NAL header, no start code). */
    private fun hevcSpsDims(sps: ByteArray): Pair<Int, Int>? = try {
        val r = BitReader(sps, 2)
        r.u(4)                       // sps_video_parameter_set_id
        val maxSub = r.u(3)          // sps_max_sub_layers_minus1
        r.u(1)                       // sps_temporal_id_nesting_flag
        // profile_tier_level(profilePresent=1, maxSub): 88 fixed bits + level
        r.u(8); repeat(32) { r.u(1) }; r.u(32); r.u(16); r.u(8)
        if (maxSub > 0) {
            val prof = BooleanArray(maxSub); val lev = BooleanArray(maxSub)
            for (i in 0 until maxSub) { prof[i] = r.u(1) == 1; lev[i] = r.u(1) == 1 }
            for (i in maxSub until 8) r.u(2)
            for (i in 0 until maxSub) {
                if (prof[i]) { r.u(8); repeat(32) { r.u(1) }; r.u(32); r.u(16) }
                if (lev[i]) r.u(8)
            }
        }
        r.ue()                       // sps_seq_parameter_set_id
        if (r.ue() == 3) r.u(1)      // chroma_format_idc (+separate_colour_plane_flag)
        val w = r.ue(); val h = r.ue()
        if (w in 16..8192 && h in 16..8192) Pair(w, h) else null
    } catch (_: Exception) { null }

    /** Frame dimensions from a raw H.264 SPS NAL (1-byte NAL header, no start code). */
    private fun h264SpsDims(sps: ByteArray): Pair<Int, Int>? = try {
        val r = BitReader(sps, 1)
        val profileIdc = r.u(8)
        r.u(8); r.u(8)               // constraint flags + level_idc
        r.ue()                       // seq_parameter_set_id
        if (profileIdc in intArrayOf(100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135)) {
            val chroma = r.ue()
            if (chroma == 3) r.u(1)  // separate_colour_plane_flag
            r.ue(); r.ue(); r.u(1)   // bit depths + qpprime bypass
            if (r.u(1) == 1) {       // seq_scaling_matrix_present_flag
                val lists = if (chroma != 3) 8 else 12
                for (i in 0 until lists) {
                    if (r.u(1) == 1) {
                        val size = if (i < 6) 16 else 64
                        var last = 8; var next = 8
                        for (j in 0 until size) {
                            if (next != 0) next = (last + r.se() + 256) % 256
                            if (next != 0) last = next
                        }
                    }
                }
            }
        }
        r.ue()                       // log2_max_frame_num_minus4
        when (r.ue()) {              // pic_order_cnt_type
            0 -> r.ue()
            1 -> { r.u(1); r.se(); r.se(); repeat(r.ue()) { r.se() } }
        }
        r.ue(); r.u(1)               // max_num_ref_frames + gaps allowed
        val w = (r.ue() + 1) * 16
        val h = (r.ue() + 1) * 16 * (2 - r.u(1)) // frame_mbs_only_flag
        if (w in 16..8192 && h in 16..8192) Pair(w, h) else null
    } catch (_: Exception) { null }

    // ---------------- per-slot video pane ----------------

    /** Carries the MediaFormat HDR key values to set before decoder configure(). */
    private data class HdrHints(
        val colorStandard: Int?,
        val colorTransfer: Int?,
        val colorRange: Int?,
    )

    private inner class Pane(val slot: Int) {
        var surfaceView: View? = null  // TextureView (matrix-zoomable); SurfaceView only as fallback
        var surface: Surface? = null
        var fillColor: Int = Color.parseColor("#00E5FF")
        var lastFormat: MediaFormat? = null
        val active: Boolean get() = surfaceView != null
        // Set when the decode path threw and the codec was released for rebuild; the Rust
        // read loop polls it (decoderStatus command) and requests a host IDR so the fresh
        // decoder gets a reference frame immediately instead of at the 10 s safety GOP.
        val decoderFailed = AtomicBoolean(false)
        // Set when an access unit was thrown away before decode (backlog over its cap, or no
        // input buffer in time): the reference chain is broken until a keyframe, so the Rust
        // read loop (decoderStatus poll) asks the host for an IDR. These drops used to be
        // silent — the picture stayed smeared until the ~10 s safety GOP.
        val needIdr = AtomicBoolean(false)
        // Display refresh vote for this pane's surface (1.3); 0 = none.
        private var voteRate = 0f

        /** Surface.setFrameRate on a SurfaceView surface (API 30+). A TextureView's surface
         *  is not a compositor layer — its vote goes through preferredDisplayModeId instead. */
        fun applyFrameRate(rate: Float) {
            voteRate = rate
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R || surfaceView !is SurfaceView) return
            val s = surface ?: return // applied from surfaceCreated once the surface exists
            try {
                if (!s.isValid) return
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    s.setFrameRate(rate, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE, Surface.CHANGE_FRAME_RATE_ALWAYS)
                } else {
                    s.setFrameRate(rate, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE)
                }
            } catch (e: Exception) { Log.w(TAG, "slot $slot setFrameRate($rate) failed: ${e.message}") }
        }

        // The low-latency options level the current codec configured at (2.20 try memory).
        private var lastTryKey: String? = null
        private var lastTry = 0

        // ── Decoupled decode feed (Moonlight-style) ─────────────────────────────
        // feedAu() enqueues + returns IMMEDIATELY; this dedicated thread drains the
        // queue and runs the (blocking) decode. Previously feedAndDrain ran inline on
        // the Rust read loop's synchronous IPC call — dequeueInputBuffer's 10 ms block
        // + decode capped throughput at ~90 fps, so at 120 fps the unbounded data_rx
        // backed up to ~1 s latency. Decoupling lets the read loop drain at line rate.
        private val inputQueue = java.util.concurrent.LinkedBlockingDeque<ByteArray>()
        @Volatile private var decoderRunning = false
        private var decoderThread: Thread? = null

        // AUs thrown away before decode (backlog guard + input-buffer timeout), cumulative.
        // Atomic: the feed thread (enqueue) and the decoder thread (feedAndDrain) both count.
        private val droppedAus = AtomicLong(0L)
        // Of those, the input-buffer timeouts (the decoder held every input buffer: behind).
        // Backlog-guard drops also follow a network burst on a decoder with room to spare.
        private val stalledAus = AtomicLong(0L)

        /** Pictures the decoder put out (cumulative; reset when the codec is rebuilt). */
        fun decodedFrames(): Long = framesOut
        /** AUs dropped before decode (cumulative). */
        fun droppedAuCount(): Long = droppedAus.get()
        /** AUs that found no decoder input buffer in time (cumulative). */
        fun stalledAuCount(): Long = stalledAus.get()

        fun enqueue(au: ByteArray) {
            // Runaway guard: steady-state the decoder keeps up so the queue stays ~empty;
            // if it ever can't, cap the backlog (drop oldest) so latency can't balloon.
            // Dropping tears the HEVC/AVC reference chain, so make it VISIBLE: this used to
            // discard ~96% of all frames silently while the inflight gate was wedged.
            while (inputQueue.size > 16) {
                inputQueue.pollFirst()
                val n = droppedAus.incrementAndGet()
                needIdr.set(true)
                if (n % 100 == 1L) Log.w(TAG, "slot $slot input backlog: dropped $n AUs total")
            }
            inputQueue.offerLast(au)
            startDecoderThread()
        }

        private fun startDecoderThread() {
            if (decoderRunning) return
            decoderRunning = true
            decoderThread = Thread {
                // A4: this is the latency-critical decode→present thread — run it at
                // URGENT_DISPLAY so the scheduler favours it over background work
                // (Moonlight runs its MediaCodec rendering thread at this priority).
                try { android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY) } catch (_: Exception) {}
                while (decoderRunning) {
                    val au = try { inputQueue.takeFirst() } catch (e: InterruptedException) { break }
                    // NO inflight gate here (Moonlight model): feed whenever the decoder has a
                    // free input buffer. The old framesQueued-framesOut spin gate WEDGED — any
                    // work completing without an output picture (decoder-rejected buffer,
                    // parameter-set-only AU, spin-up frames) inflated the diff forever, and once
                    // it stuck above the limit every AU paid the full spin timeout → ~4 fps
                    // "frozen video" while the HW decoder sat idle. Backpressure already exists
                    // three ways: dequeueInputBuffer's bounded wait in feedAndDrain (input pool
                    // exhaustion is the natural bound), the 16-AU inputQueue cap (drop-oldest),
                    // and the render thread's keep-latest present which bounds PRESENTED latency
                    // to ~1 frame regardless of decoder depth. The vendor low-latency keys
                    // (applyLowLatencyOptions) bound the decoder-internal depth itself.
                    // A24: recycle the AU byte[] back to the free-list once feed() has copied
                    // it into the codec input buffer, so the socket reader can reuse it instead
                    // of allocating per frame (cuts GC churn in the hot path).
                    try { feed(au) } catch (e: Exception) { Log.e(TAG, "slot $slot decode-thread error", e) }
                    finally { recycleAu(au) }
                }
            }.apply { isDaemon = true; name = "pulsar-dec-$slot"; start() }
        }

        fun stopDecoderThread() {
            decoderRunning = false
            decoderThread?.interrupt()
            decoderThread = null
            inputQueue.clear()
        }

        // ── Render thread (Moonlight MediaCodecDecoderRenderer model) ───────────
        // Drains decoded output + presents on its OWN thread, so the input-feed thread's
        // dequeueInputBuffer block can't stall presentation. Single-threaded feed+drain
        // stuttered under heavy motion (outFps swung 9↔149, inflight stuck at 4) because
        // the 10ms input block delayed the output drain. ONLY this thread touches the
        // output side (MediaCodec allows concurrent input/output; two output-drainers
        // would crash). Stopped + joined BEFORE the codec is released (see releaseCodec).
        @Volatile private var renderRunning = false
        private var renderThread: Thread? = null

        private fun startRenderThread() {
            if (renderRunning) return
            renderRunning = true
            renderThread = Thread {
                try { android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY) } catch (_: Exception) {}
                while (renderRunning) {
                    val c = codec
                    if (c == null) { try { Thread.sleep(2) } catch (_: InterruptedException) { break }; continue }
                    try {
                        var renderIdx = -1
                        // Block up to 8ms for the next decoded frame, then non-blocking-drain
                        // any extra (keep-latest), present only the newest with present-now.
                        var outIdx = c.dequeueOutputBuffer(decInfo, 8000)
                        while (outIdx >= 0 || outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                            if (outIdx >= 0) {
                                framesOut++
                                if (renderIdx >= 0) c.releaseOutputBuffer(renderIdx, false)
                                renderIdx = outIdx
                            } else { lastFormat = c.outputFormat; applyAspect(c.outputFormat) }
                            outIdx = c.dequeueOutputBuffer(decInfo, 0)
                        }
                        if (renderIdx >= 0) c.releaseOutputBuffer(renderIdx, System.nanoTime())
                    } catch (e: IllegalStateException) {
                        // codec released/reconfigured under us — loop re-reads `codec`.
                        try { Thread.sleep(2) } catch (_: InterruptedException) { break }
                    } catch (e: Exception) {
                        if (renderRunning) Log.w(TAG, "slot $slot render-thread: ${e.message}")
                    }
                }
            }.apply { isDaemon = true; name = "pulsar-render-$slot"; start() }
        }

        private fun stopRenderThread() {
            renderRunning = false
            renderThread?.interrupt()
            try { renderThread?.join(200) } catch (_: Exception) {}
            renderThread = null
        }

        // ── Raw AU socket (loopback) ────────────────────────────────────────────
        // The Rust read loop writes length-prefixed access units here instead of the
        // per-frame base64+JSON IPC (which marshalled at ~12 ms/call → capped ~84 fps
        // → 120 fps backlog = ~1 s latency). Reader thread pushes raw bytes straight
        // to the decoder queue. Idempotent: one server per pane for the session.
        private var auServer: java.net.ServerSocket? = null
        @Volatile private var auSocketRunning = false
        private var auThread: Thread? = null

        // A24: small free-list of AU byte[]s reused across frames to cut GC churn in the
        // hot socket-reader path. The socket reader obtains a buffer (obtainAu); the decoder
        // thread returns it (recycleAu) once feed() has copied it into the codec input buffer.
        // We only reuse a buffer whose size EXACTLY matches the frame, because the array's
        // .size IS the AU length everywhere downstream (enqueue/feed/queueInputBuffer).
        private val auFreeList = java.util.ArrayList<ByteArray>(8)
        private val auFreeLock = Any()
        private fun obtainAu(len: Int): ByteArray {
            synchronized(auFreeLock) {
                val it = auFreeList.iterator()
                while (it.hasNext()) {
                    val b = it.next()
                    if (b.size == len) { it.remove(); return b }
                }
            }
            return ByteArray(len)
        }
        private fun recycleAu(au: ByteArray) {
            // Bound the pool so an I-frame size spike can't pin memory; extras are left to GC.
            synchronized(auFreeLock) { if (auFreeList.size < 8) auFreeList.add(au) }
        }

        fun ensureAuSocket(): Int {
            auServer?.let { return it.localPort }
            val srv = java.net.ServerSocket()
            srv.bind(java.net.InetSocketAddress(java.net.InetAddress.getByName("127.0.0.1"), 0))
            auServer = srv
            auSocketRunning = true
            startDecoderThread()
            auThread = Thread {
                // A4: raise the AU-reader above default so socket reads (and the enqueue that
                // wakes the decoder) aren't starved by background threads. Kept just below the
                // decoder's URGENT_DISPLAY so the decode→present thread still wins the CPU.
                try { android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_DISPLAY) } catch (_: Exception) {}
                while (auSocketRunning) {
                    try {
                        val sock = srv.accept()
                        sock.tcpNoDelay = true
                        val ins = java.io.DataInputStream(java.io.BufferedInputStream(sock.getInputStream(), 1 shl 20))
                        while (auSocketRunning) {
                            val len = ins.readInt() // big-endian frame length
                            if (len <= 0 || len > (8 shl 20)) break
                            val au = obtainAu(len) // A24: reuse a pooled byte[] when one matches
                            ins.readFully(au)
                            enqueue(au)
                        }
                    } catch (e: Exception) {
                        if (auSocketRunning) Log.w(TAG, "slot $slot au-socket reader ended: ${e.message}")
                    }
                }
            }.apply { isDaemon = true; name = "pulsar-ausock-$slot"; start() }
            Log.i(TAG, "slot $slot au-socket listening on ${srv.localPort}")
            return srv.localPort
        }

        fun stopAuSocket() {
            auSocketRunning = false
            try { auServer?.close() } catch (_: Exception) {}
            auServer = null
            auThread?.interrupt(); auThread = null
        }

        // Last decoded video size (for the `video-size` event that drives JS's
        // aspect-correct zoom math).
        var videoW = 0
        var videoH = 0

        // Current zoom/pan transform = the video's destination rect on screen,
        // NORMALIZED to the surface [0..1] (w/h > 1 = zoomed in). Identity-ish full
        // until the first format gives us a fit rect. AnyDesk/RustDesk-style pinch:
        // JS owns the math (it knows the CSS-pixel geometry); native just applies the
        // rect as a TextureView Matrix — a SurfaceView's surface buffer does NOT
        // reliably follow a beyond-parent layout, so we render into a TextureView and
        // transform its texture quad (which composites correctly AND is screencap-able).
        var tnX = 0f
        var tnY = 0f
        var tnW = 1f
        var tnH = 1f

        /** Apply the current normalized dest rect to the view. UI thread only. */
        fun applyTransform() {
            val v = surfaceView ?: run { Log.i(TAG, "applyTransform: no surfaceView"); return }
            if (splitMode) return // split sizing is owned by relayout()
            val parent = (v.parent as? ViewGroup) ?: run { Log.i(TAG, "applyTransform: no parent"); return }
            val W = parent.width; val H = parent.height
            if (W == 0 || H == 0) { Log.i(TAG, "applyTransform: parent ${W}x${H} zero"); return }
            if (v is TextureView) {
                // Full-screen layout; the Matrix does fit + zoom inside it. The texture
                // is drawn to the full view (W×H) by default, so to land it in the dest
                // rect we scale by (w,h) and translate by (x·W, y·H).
                val lp = v.layoutParams
                if (lp == null || lp.width != ViewGroup.LayoutParams.MATCH_PARENT ||
                    lp.height != ViewGroup.LayoutParams.MATCH_PARENT) {
                    v.layoutParams = FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT
                    ).also { it.gravity = Gravity.TOP or Gravity.START }
                }
                val m = Matrix()
                m.setScale(tnW, tnH)
                m.postTranslate(tnX * W, tnY * H)
                v.setTransform(m)
                v.invalidate()
                Log.i(TAG, "applyTransform slot=$slot rect=($tnX,$tnY,$tnW,$tnH) parent=${W}x${H} TextureView")
            } else {
                // SurfaceView fallback: size by layout (works while within parent bounds).
                val lp = FrameLayout.LayoutParams((tnW * W).toInt(), (tnH * H).toInt())
                lp.gravity = Gravity.TOP or Gravity.START
                lp.leftMargin = (tnX * W).toInt()
                lp.topMargin = (tnY * H).toInt()
                v.layoutParams = lp
                v.requestLayout()
                Log.i(TAG, "applyTransform slot=$slot rect=($tnX,$tnY,$tnW,$tnH) parent=${W}x${H} SurfaceView-layout")
            }
        }

        private val lock = Any()
        private var codec: MediaCodec? = null
        private var configured = false
        private var mime: String? = null
        private var pts = 0L
        private var vps: ByteArray? = null
        private var sps: ByteArray? = null
        private var pps: ByteArray? = null
        private var pendingCanned = false
        private var cannedThread: Thread? = null
        // The largest picture the running decoder was configured for (buildFormat): the declared
        // adaptive-playback max, or the configured size itself when the decoder has no adaptive
        // playback. null = unknown (AV1, an SPS that didn't parse) → never checked.
        private var decoderMax: Pair<Int, Int>? = null
        private var decoderAdaptive = false

        fun ensureSurface(parent: ViewGroup) {
            if (surfaceView != null) return
            val lp = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT
            )
            // TextureView everywhere (was emulator-only). Two reasons:
            //  1. Pinch-zoom/pan needs setTransform(Matrix); a SurfaceView's surface
            //     buffer does NOT reliably follow a beyond-parent layout (pan breaks).
            //  2. A TextureView lives in the normal GPU hierarchy → composites correctly
            //     under the transparent webview AND is `screencap`-capturable (a real
            //     SurfaceView is a hardware overlay screencap can't read).
            // Trade-off: ~1 frame more latency than a SurfaceView overlay. Acceptable for
            // remote-desktop; if game-mode latency ever needs the overlay back, gate this
            // on the session mode (remote→TextureView, game→SurfaceView).
            // DEFAULT: SurfaceView — Moonlight's renderer. A hardware-overlay surface the
            // decoder writes straight to (no per-frame UI-thread GPU composite), which is
            // what keeps 120fps smooth on all phones. The non-opaque TextureView pays an
            // alpha composite on the UI thread every frame and chokes at 120fps complex
            // content (measured: inflight 4→1, aus 84→113 switching to SurfaceView).
            // Opt back into TextureView (for its Matrix pinch-zoom) only via:
            //   adb shell setprop debug.pulsar.tv 1
            val useTexture = try {
                val sp = Class.forName("android.os.SystemProperties")
                val get = sp.getMethod("get", String::class.java, String::class.java)
                (get.invoke(null, "debug.pulsar.tv", "0") as String) == "1"
            } catch (_: Exception) { false }
            Log.i(TAG, "slot $slot ensureSurface useTexture=$useTexture")
            if (useTexture) {
                // Black behind the surface so the letterbox area (outside the transformed
                // texture quad) shows clean black bars, AnyDesk-style. NOTE: a TextureView
                // itself rejects setBackgroundColor ("doesn't support a background
                // drawable"), so colour the parent — it's only visible (behind the
                // transparent webview) while in a session, which is exactly when we want it.
                parent.setBackgroundColor(Color.BLACK)
                val tv = TextureView(activity)
                // Non-opaque so the uncovered letterbox area shows the black parent rather
                // than undefined/stale pixels.
                tv.isOpaque = false
                tv.surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                    override fun onSurfaceTextureAvailable(st: SurfaceTexture, w: Int, h: Int) {
                        surface = Surface(st)
                        if (pendingCanned) { pendingCanned = false; startCanned(surface!!) }
                        synchronized(lock) { if (mime != null && !configured && canConfigure()) configure() }
                    }
                    override fun onSurfaceTextureSizeChanged(st: SurfaceTexture, w: Int, h: Int) {
                        // Rotation / size change → re-fit so the Matrix transform uses the
                        // new parent dims. Without this the transform kept the old dims and
                        // the image glitched until the next set_video_transform (a pinch).
                        lastFormat?.let { applyAspect(it) }
                    }
                    override fun onSurfaceTextureDestroyed(st: SurfaceTexture): Boolean {
                        surface = null
                        // releaseCodec (NOT inline stop/release): it also joins the render
                        // thread and resets the DIAG counters; params are retained so the
                        // recreated surface reconfigures on the next AU.
                        synchronized(lock) { releaseCodec() }
                        // The recreated surface reconfigures from the retained param sets and
                        // is fed the next AU — almost always a P-frame, which the fresh decoder
                        // has no reference for (garbage/frozen until the ~10 s safety GOP). Flag
                        // decoder-failed so the Rust keepalive poll requests a host IDR at once.
                        decoderFailed.set(true)
                        return true
                    }
                    override fun onSurfaceTextureUpdated(st: SurfaceTexture) {}
                }
                parent.addView(tv, 0, lp)
                surfaceView = tv
            } else {
                // SurfaceView punches a hole in the (transparent) webview window; the parent's
                // black fills the letterbox around the aspect-sized SurfaceView.
                parent.setBackgroundColor(Color.BLACK)
                val sv = SurfaceView(activity)
                sv.holder.setFormat(PixelFormat.OPAQUE)
                sv.holder.addCallback(object : SurfaceHolder.Callback {
                    override fun surfaceCreated(holder: SurfaceHolder) {
                        surface = holder.surface
                        if (voteRate > 0f) applyFrameRate(voteRate)
                        if (pendingCanned) { pendingCanned = false; startCanned(holder.surface) }
                        synchronized(lock) { if (mime != null && !configured && canConfigure()) configure() }
                    }
                    override fun surfaceChanged(holder: SurfaceHolder, f: Int, w: Int, h: Int) { surface = holder.surface }
                    override fun surfaceDestroyed(holder: SurfaceHolder) {
                        surface = null
                        // See onSurfaceTextureDestroyed: releaseCodec joins the render thread
                        // + resets counters; params retained for instant reconfigure.
                        synchronized(lock) { releaseCodec() }
                        // Fresh decoder will be fed a P-frame → request a host IDR via the poll.
                        decoderFailed.set(true)
                    }
                })
                parent.addView(sv, 0, lp)
                surfaceView = sv
            }
            applyTransform() // re-apply any active zoom/pan to the freshly created surface
        }

        fun arm(m: String) = synchronized(lock) {
            releaseCodec(); mime = m; pts = 0L
            // Codec change: the old stream's parameter sets don't apply to the new one.
            vps = null; sps = null; pps = null; av1SeqHeader = null
            // Fresh stream on this (pooled) pane: clear any decoder-failed flag left over
            // from the previous session's surface teardown so it doesn't trigger a spurious
            // early IDR request against the new stream.
            decoderFailed.set(false)
            needIdr.set(false)
        }

        fun feed(au: ByteArray): Boolean = synchronized(lock) {
            val wasConfigured = configured
            try {
                // The adaptive ladder moves the stream's size mid-session (an in-band SPS on the
                // host's next IDR). A size past what this decoder was configured for (a climb
                // above its adaptive max, or any size change on a decoder without adaptive
                // playback) is rebuilt from that IDR instead of fed into a decoder that rejects
                // or garbles it (Qualcomm: 'Unsupported input buffer' storm, frozen picture).
                if (configured && streamOutgrewDecoder(au)) {
                    Log.i(TAG, "slot $slot stream size outgrew the decoder (max=$decoderMax adaptive=$decoderAdaptive) — reconfiguring")
                    releaseCodec()
                }
                if (!configured) { collectParams(au); if (canConfigure()) configure() }
                if (configured) feedAndDrain(au)
            } catch (e: Exception) {
                Log.e(TAG, "slot $slot feed error", e)
                // W5-native: emit decoder-error event so the JS/Rust layer can trigger recovery
                emitDecoderError()
                // The reliable recovery channel: the Rust read loop polls this flag
                // (decoderStatus) and requests a host IDR (trigger() events don't arrive).
                decoderFailed.set(true)
                // A decoder that configured fine and then died at once: drop one level of
                // low-latency options for its next configure (Moonlight lowers them after an
                // early crash too). Only a fatal codec error in the first frames counts: a
                // corrupt AU after loss, a buffer overflow or a codec released under us says
                // nothing about the options. Capped at 4 so the picked hardware decoder stays
                // in use (try 5 is the createDecoderByType fallback).
                if (wasConfigured && isOptionCrash(e, framesOut)) lastTryKey?.let { k ->
                    val next = (lastTry + 1).coerceAtMost(4)
                    if ((decoderStartTry[k] ?: 0) < next) {
                        decoderStartTry[k] = next
                        Log.w(TAG, "slot $slot decoder $k failed at try $lastTry: next configure starts at try $next")
                    }
                }
                // Release the broken codec so the next AU triggers a fresh configure()
                releaseCodec()
            }
            configured
        }

        /** Whether [au] carries an SPS whose picture size the running decoder can't take
         *  (see [decoderMax]). Only the leading parameter-set NALs are looked at: a picture
         *  without an SPS stops the scan at its first slice. */
        private fun streamOutgrewDecoder(au: ByteArray): Boolean {
            if (isAv1()) return false
            val max = decoderMax ?: return false
            val nal = leadingSps(au) ?: return false
            val dims = (if (isH265()) hevcSpsDims(nal) else h264SpsDims(nal)) ?: return false
            return if (decoderAdaptive) dims.first > max.first || dims.second > max.second else dims != max
        }

        /** The SPS NAL (no start code) among [au]'s NALs before its first slice, else null. */
        private fun leadingSps(au: ByteArray): ByteArray? {
            val n = au.size; var p = 0
            while (p < n) {
                val sl = startCodeLen(au, p, n)
                if (sl == 0) { p++; continue }
                val start = p + sl
                if (start >= n) return null
                val h265 = isH265()
                val type = if (h265) (au[start].toInt() shr 1) and 0x3F else au[start].toInt() and 0x1F
                val vcl = if (h265) type < 32 else type in 1..5
                if (vcl) return null
                if (type == (if (h265) 33 else 7)) {
                    var end = start + 1
                    while (end < n && startCodeLen(au, end, n) == 0) end++
                    return au.copyOfRange(start, end)
                }
                p = start
            }
            return null
        }

        /** Busy hardware or a transient state, not a property of the options. */
        private fun isResourceError(e: Exception): Boolean {
            if (e !is MediaCodec.CodecException) return false
            if (e.isTransient) return true
            return Build.VERSION.SDK_INT >= Build.VERSION_CODES.M &&
                (e.errorCode == MediaCodec.CodecException.ERROR_INSUFFICIENT_RESOURCE ||
                    e.errorCode == MediaCodec.CodecException.ERROR_RECLAIMED)
        }

        /** A fatal codec error right after configure: the only feed() failure that may be the
         *  low-latency options' fault. */
        private fun isOptionCrash(e: Exception, outFrames: Long): Boolean =
            e is MediaCodec.CodecException && !e.isTransient && !e.isRecoverable &&
                !isResourceError(e) && outFrames < OPTION_CRASH_FRAMES

        private fun isH265() = mime == "video/hevc"
        private fun isAv1()  = mime == "video/av01"

        // W5-native: AV1 sequence header OBU (stored until configure() is called)
        private var av1SeqHeader: ByteArray? = null

        private fun collectParams(au: ByteArray) {
            when {
                isAv1() -> {
                    // AV1: sequence header OBU has obu_type == 1 (bits [7:3] of first byte = 0b00001).
                    // Walk all OBUs in the temporal unit looking for type 1.
                    var off = 0
                    while (off < au.size) {
                        val obuHeader = au[off].toInt() and 0xFF
                        val obuType = (obuHeader shr 3) and 0x0F
                        val hasExtension = (obuHeader shr 2) and 1
                        val hasSizeField = (obuHeader shr 1) and 1
                        off++ // consume obu_header
                        if (hasExtension != 0) off++ // skip obu_extension_header
                        // Decode leb128 size if present
                        val obuSize: Int
                        if (hasSizeField != 0) {
                            var sz = 0; var shift = 0; var more = true
                            while (off < au.size && more) {
                                val b = au[off++].toInt() and 0xFF
                                sz = sz or ((b and 0x7F) shl shift); shift += 7
                                more = (b and 0x80) != 0
                            }
                            obuSize = sz
                        } else {
                            obuSize = au.size - off
                        }
                        if (obuType == 1 && obuSize > 0 && off + obuSize <= au.size) {
                            // Sequence header OBU — store the full OBU (header+size+payload)
                            // for use as csd-0 in the MediaFormat.
                            // csd-0 for video/av01 is the raw sequence header OBU bytes.
                            av1SeqHeader = au.copyOfRange(off - 1 - (if (hasExtension != 0) 1 else 0) - (if (hasSizeField != 0) countLeb128(obuSize) else 0), off + obuSize)
                            break
                        }
                        if (obuSize > 0) off += obuSize
                    }
                }
                isH265() -> {
                    for (nal in splitAnnexB(au)) {
                        if (nal.isEmpty()) continue
                        when ((nal[0].toInt() shr 1) and 0x3F) { 32 -> vps = nal; 33 -> sps = nal; 34 -> pps = nal }
                    }
                }
                else -> {
                    for (nal in splitAnnexB(au)) {
                        if (nal.isEmpty()) continue
                        when (nal[0].toInt() and 0x1F) { 7 -> sps = nal; 8 -> pps = nal }
                    }
                }
            }
        }

        /** Count the number of bytes needed to encode [value] as LEB128. */
        private fun countLeb128(value: Int): Int {
            var v = value; var n = 0
            do { v = v ushr 7; n++ } while (v != 0)
            return n
        }

        private fun canConfigure(): Boolean {
            if (surface == null) return false
            return when {
                isAv1()  -> av1SeqHeader != null
                isH265() -> vps != null && sps != null && pps != null
                else     -> sps != null && pps != null
            }
        }

        private fun configure() {
            val s = surface ?: return
            val m = mime ?: return
            var lastErr: Exception? = null
            // A10: explicitly pick a hardware decoder up-front — createDecoderByType can hand
            // us a c2.android.*/omx.google.* software codec (glitches/lags). null = no HW
            // decoder found → fall back to createDecoderByType inside the loop.
            val pickedName = pickDecoderName(m)
            // Moonlight MediaCodecHelper port: try most→least aggressive low-latency
            // options; the FIRST MediaFormat that configures wins. The vendor keys (esp.
            // Qualcomm vendor.qti-ext-dec-low-latency) are what actually make HW decoders
            // emit frames immediately — KEY_LOW_LATENCY alone is widely IGNORED, so the
            // decoder otherwise buffers a deep queue = the visible lag.
            // 2.20: start at the options level that last WORKED for this decoder (not 0 every
            // time): a runtime failure moved it one step less aggressive (feed()), and a
            // reconfigure must not walk back into the option set that just broke it.
            val tryKey = pickedName ?: m
            val firstTry = (decoderStartTry[tryKey] ?: 0).coerceIn(0, 4)
            // Every failed level so far was a rejection of the options (not busy hardware).
            var optionRejects = true
            for (tryNumber in firstTry..5) {
                var c: MediaCodec? = null
                try {
                    // A10: instantiate the explicitly-picked HW decoder BY NAME (so the vendor
                    // low-latency keying in applyLowLatencyOptions, which switches on c.name, still
                    // targets it). On the final retry (or when none was found) fall back to
                    // createDecoderByType as a last resort so we always get *a* working decoder.
                    c = if (pickedName != null && tryNumber < 5) MediaCodec.createByCodecName(pickedName)
                        else MediaCodec.createDecoderByType(m)
                    val decName = c.name.lowercase()
                    val fmt = buildFormat(m, c)
                    applyLowLatencyOptions(fmt, decName, tryNumber)
                    c.configure(fmt, s, null, 0)
                    c.start()
                    codec = c
                    configured = true
                    // Remember a higher level only when the lower ones rejected the options;
                    // a resource / transient failure (quad split, a restream racing the old
                    // instance's release) is not a reason to drop options for the process.
                    if (tryNumber in (firstTry + 1)..4 && optionRejects) decoderStartTry[tryKey] = tryNumber
                    lastTryKey = tryKey; lastTry = tryNumber
                    Log.i(TAG, "slot $slot decoder=${c.name} configured (try=$tryNumber, m=$m)")
                    return
                } catch (e: Exception) {
                    lastErr = e
                    // No codec instance (create failed) or a resource/transient error: the
                    // options were not what failed.
                    if (c == null || isResourceError(e)) optionRejects = false
                    try { c?.release() } catch (_: Exception) {}
                }
            }
            Log.e(TAG, "slot $slot configure failed after retries: $m", lastErr)
            emitDecoderError()
            throw lastErr ?: RuntimeException("configure failed")
        }

        /**
         * A10: choose the best decoder name for [m]. Enumerate the REGULAR_CODECS list, skip
         * Google/AOSP software decoders (c2.android.* / omx.google.*), and prefer a hardware-
         * accelerated one. Returns the chosen name, or null to fall back to createDecoderByType.
         * Picked by NAME (not createDecoderByType) so the vendor low-latency keying — which
         * switches on the decoder name — still targets the HW decoder.
         */
        private fun pickDecoderName(m: String): String? = try {
            DecoderProbe.pickDecoder(m)?.name
        } catch (e: Exception) {
            Log.w(TAG, "slot $slot pickDecoderName error", e); null
        }

        /** Base MediaFormat (csd + HDR color) — rebuilt fresh for each configure attempt.
         *  Takes the chosen [decoder] so it can query adaptive-playback support (A21). */
        private fun buildFormat(m: String, decoder: MediaCodec): MediaFormat {
            // Real stream dimensions from the SPS. Hardcoding 1920x1080 here broke ANY larger
            // stream on Qualcomm: a 2560x1440 host produced a steady 'QC2V4L2 Unsupported
            // input buffer' reject storm (works completing with no output picture) that
            // wedged the inflight gate at ~4 fps — the "frozen video" bug.
            val dims = when {
                isAv1()  -> null // decoder reads dimensions from the sequence header csd
                isH265() -> sps?.let { hevcSpsDims(it) }
                else     -> sps?.let { h264SpsDims(it) }
            }
            if (dims != null) Log.i(TAG, "slot $slot SPS dims ${dims.first}x${dims.second}")
            else Log.w(TAG, "slot $slot SPS dims unknown ($m) — adaptive max disabled")
            val fmt = MediaFormat.createVideoFormat(m, dims?.first ?: 1920, dims?.second ?: 1080)
            when {
                isAv1()  -> fmt.setByteBuffer("csd-0", ByteBuffer.wrap(av1SeqHeader!!))
                isH265() -> fmt.setByteBuffer("csd-0", ByteBuffer.wrap(withStart(vps!!) + withStart(sps!!) + withStart(pps!!)))
                else     -> { fmt.setByteBuffer("csd-0", ByteBuffer.wrap(withStart(sps!!))); fmt.setByteBuffer("csd-1", ByteBuffer.wrap(withStart(pps!!))) }
            }
            hdrMediaFormatHints?.let { hints ->
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                    hints.colorStandard?.let { fmt.setInteger(MediaFormat.KEY_COLOR_STANDARD, it) }
                    hints.colorTransfer?.let { fmt.setInteger(MediaFormat.KEY_COLOR_TRANSFER, it) }
                    hints.colorRange?.let   { fmt.setInteger(MediaFormat.KEY_COLOR_RANGE,    it) }
                }
            }
                // SDR: what a stream that carries no colour description is taken to be — Pulsar's
                // rule, BT.709 limited (the bitstream's own VUI still wins over these keys).
                ?: run {
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                        fmt.setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                        fmt.setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
                        fmt.setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
                    }
                }
            // No adaptive playback (or it can't be declared): the configured size is the limit.
            decoderMax = dims; decoderAdaptive = false
            // A21: if the decoder supports adaptive playback, declare the max resolution +
            // a frame-rate hint up front. Then a mid-session host resolution change
            // (Parsec-style) is absorbed IN-PLACE by the decoder instead of a multi-100ms
            // teardown+reconfigure (a long freeze/green). Max = the actual stream size
            // (with 1080p as a floor for headroom on small streams); when the SPS parse
            // fails, DON'T declare a max — a too-small max makes Qualcomm reject every
            // input buffer, which is far worse than losing in-place res switches.
            try {
                val caps = decoder.codecInfo.getCapabilitiesForType(m)
                if (dims != null && caps != null && caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_AdaptivePlayback)) {
                    fmt.setInteger(MediaFormat.KEY_MAX_WIDTH, maxOf(dims.first, 1920))
                    fmt.setInteger(MediaFormat.KEY_MAX_HEIGHT, maxOf(dims.second, 1080))
                    decoderMax = Pair(maxOf(dims.first, 1920), maxOf(dims.second, 1080)); decoderAdaptive = true
                    // Frame-rate hint = the panel refresh rate (best available "fps"; the decode
                    // path carries no explicit stream fps). Best-effort, defaults to 60.
                    val fps = try {
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) (activity.display?.refreshRate ?: 60f).toInt()
                        else @Suppress("DEPRECATION") activity.windowManager.defaultDisplay.refreshRate.toInt()
                    } catch (_: Exception) { 60 }
                    fmt.setInteger(MediaFormat.KEY_FRAME_RATE, fps.coerceIn(24, 240))
                }
            } catch (_: Exception) {} // best-effort; never block configure() on the adaptive hint
            return fmt
        }

        /**
         * Port of Moonlight MediaCodecHelper.setDecoderLowLatencyOptions: apply low-latency
         * MediaFormat keys most→least aggressive (lower tryNumber = more keys). Vendor keys are
         * gated on the decoder name prefix. Unknown keys are usually ignored; ones that make
         * configure() throw are dropped by the next retry.
         */
        private fun applyLowLatencyOptions(fmt: MediaFormat, decName: String, tryNumber: Int) {
            if (tryNumber < 1 && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            if (tryNumber < 2) {
                fmt.setInteger("vdec-lowlatency", 1) // MediaTek / Amlogic legacy AOSP key
            }
            if (tryNumber < 3 && Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                // Moonlight's per-vendor gate (MediaCodecHelper.decoderSupportsMaxOperatingRate):
                // OPERATING_RATE=MAX (decode ASAP, don't pace output to the input PTS) only on
                // Qualcomm minus Adreno 620 SoCs; realtime PRIORITY=0 everywhere else. Never both:
                // a decoder asked for realtime priority at a rate it can't meet crashes.
                if (DecoderProbe.supportsMaxOperatingRate(decName)) {
                    fmt.setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
                } else {
                    fmt.setInteger(MediaFormat.KEY_PRIORITY, 0)
                }
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                when {
                    decName.startsWith("omx.qcom") || decName.startsWith("c2.qti") -> {
                        // Qualcomm (Snapdragon) — THE keys that fix HEVC/AVC decoder buffering.
                        if (tryNumber < 4) fmt.setInteger("vendor.qti-ext-dec-picture-order.enable", 1)
                        if (tryNumber < 5) fmt.setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                    }
                    decName.startsWith("omx.hisi") || decName.startsWith("c2.hisi") -> {
                        if (tryNumber < 4) {
                            fmt.setInteger("vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req", 1)
                            fmt.setInteger("vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-rdy", -1)
                        }
                    }
                    decName.startsWith("omx.exynos") || decName.startsWith("c2.exynos") -> {
                        if (tryNumber < 4) fmt.setInteger("vendor.rtc-ext-dec-low-latency.enable", 1)
                    }
                    decName.startsWith("omx.amlogic") || decName.startsWith("c2.amlogic") -> {
                        if (tryNumber < 4) fmt.setInteger("vendor.low-latency.enable", 1)
                    }
                }
            }
        }

        // ── Decode pipeline counters (cheap longs; NO per-frame allocation) ─────
        private val decInfo = MediaCodec.BufferInfo() // hoisted (was per-call alloc → GC)
        // @Volatile: framesQueued is written by the decode thread, framesOut by the render
        // thread, and the inflight gate reads both cross-thread.
        @Volatile private var framesQueued = 0L
        @Volatile private var framesOut = 0L
        // framesQueued/framesOut are DIAG-only now (the inflight feed gate was removed —
        // it wedged on works that complete without an output picture).
        private var lastDiagOut = 0L
        private var diagLastNs = 0L

        private fun feedAndDrain(au: ByteArray) {
            val c = codec ?: return
            var inIdx = c.dequeueInputBuffer(10_000)
            if (inIdx < 0) {
                // Input pool momentarily full. The render thread drains output concurrently
                // (which frees input buffers), so wait briefly + retry rather than dropping the
                // AU (a lost P/I-frame = green until the next host GOP). Do NOT drain output
                // here — only the render thread may touch the output side (concurrent
                // dequeueOutputBuffer from two threads crashes MediaCodec).
                inIdx = c.dequeueInputBuffer(10_000)
                if (inIdx < 0) {
                    // The AU is lost to the decoder: say so (the Rust loop requests an IDR and
                    // counts the drop toward "decoder can't keep up").
                    droppedAus.incrementAndGet()
                    stalledAus.incrementAndGet()
                    needIdr.set(true)
                    emitDecoderError()
                    return
                }
            }
            val buf = c.getInputBuffer(inIdx)!!
            buf.clear(); buf.put(au)
            // Real-time PTS (µs): monotonic + reflects the TRUE cadence, so a decoder that
            // paces output by PTS runs at the real fps. The old fixed 33_333 (=30fps) tag
            // mis-paced a 60/120fps stream. (Render still uses present-now, not PTS.)
            pts = maxOf(pts + 1, System.nanoTime() / 1000)
            c.queueInputBuffer(inIdx, 0, au.size, pts, 0)
            framesQueued++
            startRenderThread() // idempotent — the output drain/present runs on its own thread
            // Light diag (~2s): output fps + in-flight depth. No per-frame allocation.
            val now = System.nanoTime()
            if (diagLastNs == 0L) { diagLastNs = now; lastDiagOut = framesOut }
            else if (now - diagLastNs > 2_000_000_000L) {
                val secs = (now - diagLastNs) / 1e9
                Log.i(TAG, "slot $slot DIAG outFps=${"%.1f".format((framesOut - lastDiagOut) / secs)} inflight=${framesQueued - framesOut}")
                diagLastNs = now; lastDiagOut = framesOut
            }
        }

        /**
         * Moonlight model (MediaCodecDecoderRenderer): drain to the NEWEST decoded frame and
         * render only that, dropping every older frame with releaseOutputBuffer(idx, false).
         * Rendering every queued frame lets a decode/network burst pile up in the SurfaceView's
         * BufferQueue — each frame then waits a vsync, so end-to-end latency grows without bound
         * and never recovers (the "buffer keeps accumulating → jumps to ~0.5 s" symptom).
         * Keeping only the latest bounds latency to ~1 frame after any burst.
         * (Surface-output decoders write pixels straight to the Surface, so info.size is 0 for a
         * real frame — never gate render on info.size, that renders nothing → green surface.)
         *
         * A3: also called before retrying a failed input dequeue — releasing output buffers here
         * is what frees the decoder's input buffers.
         */
        private fun drainOutputAndRender() {
            val c = codec ?: return
            var renderIdx = -1
            while (true) {
                val outIdx = c.dequeueOutputBuffer(decInfo, 0)
                when {
                    outIdx >= 0 -> {
                        framesOut++
                        if (renderIdx >= 0) c.releaseOutputBuffer(renderIdx, false) // drop the older frame
                        renderIdx = outIdx
                    }
                    outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> { lastFormat = c.outputFormat; applyAspect(c.outputFormat) }
                    else -> break
                }
            }
            // Render with an explicit present timestamp of "now" (Moonlight latency mode),
            // NOT releaseOutputBuffer(idx, true). The boolean variant queues frames to the
            // SurfaceView's BufferQueue in order with no dropping, so a burst piles up and each
            // frame waits a vsync → latency accumulates and never recovers. Submitting an explicit
            // present time lets SurfaceFlinger drop superseded frames (only the latest before each
            // vsync is shown), so latency stays bounded.
            if (renderIdx >= 0) c.releaseOutputBuffer(renderIdx, System.nanoTime())
        }

        // W5-native: HDR hints to apply during configure()
        private var hdrMediaFormatHints: HdrHints? = null

        /**
         * W5-native: Switch this pane's video surface and MediaFormat HDR mode.
         * mode: "sdr" | "hdr10" | "hlg"
         */
        fun setHdrMode(mode: String) {
            hdrMediaFormatHints = when (mode) {
                "hdr10" -> HdrHints(
                    colorStandard = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) MediaFormat.COLOR_STANDARD_BT2020 else null,
                    colorTransfer  = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) MediaFormat.COLOR_TRANSFER_ST2084 else null,
                    colorRange     = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) MediaFormat.COLOR_RANGE_FULL else null,
                )
                "hlg" -> HdrHints(
                    colorStandard = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) MediaFormat.COLOR_STANDARD_BT2020 else null,
                    colorTransfer  = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) MediaFormat.COLOR_TRANSFER_HLG else null,
                    colorRange     = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) MediaFormat.COLOR_RANGE_FULL else null,
                )
                else -> null // SDR — no HDR flags
            }

            // Update the Window color mode (API 26+) so the display pipeline
            // knows to apply HDR tone-mapping / wide colour gamut.
            // SurfaceView has no setColorMode — the color mode is a Window attribute.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                try {
                    activity.window.colorMode = when (mode) {
                        "hdr10", "hlg" -> ActivityInfo.COLOR_MODE_HDR
                        else           -> ActivityInfo.COLOR_MODE_DEFAULT
                    }
                } catch (_: Exception) {} // best-effort; some devices/configs may reject
            }

            // Also update the Surface's data space (API 33+) for immediate colour
            // pipeline hint — the compositor uses this to route the surface to the
            // right HW path before the first decoded frame arrives.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                val holder = (surfaceView as? SurfaceView)?.holder
                if (holder != null) {
                    val dataSpace = when (mode) {
                        "hdr10" -> android.hardware.DataSpace.DATASPACE_BT2020_PQ
                        "hlg"   -> android.hardware.DataSpace.DATASPACE_BT2020_HLG
                        else    -> android.hardware.DataSpace.DATASPACE_SRGB
                    }
                    holder.surface?.let {
                        try {
                            // Surface.setDataSpace is a hidden API on some builds — use reflection
                            // as a best-effort; failures here are non-fatal.
                            val m = Surface::class.java.getMethod("setDataSpace", Int::class.javaPrimitiveType)
                            m.invoke(it, dataSpace)
                        } catch (_: Exception) {}
                    }
                }
            }

            Log.i(TAG, "slot $slot HDR mode set: $mode (hints=$hdrMediaFormatHints)")
        }

        /**
         * W5-native: Emit a `decoder-error` event to the webview so the JS/Rust layer
         * can trigger keyframe recovery (W5-decoder-recovery).
         * Payload: { slot: Int }
         */
        private fun emitDecoderError() {
            try {
                val payload = JSObject()
                payload.put("slot", slot)
                trigger("decoder-error", payload)
            } catch (e: Exception) {
                Log.w(TAG, "slot $slot emitDecoderError failed", e)
            }
        }

        /**
         * Compute the base (un-zoomed) destination rect for the current aspect mode
         * and apply it, then notify JS of the video size. A FORMAT_CHANGED resets to
         * fit; an active pinch is re-driven by JS via `set_video_transform` on the
         * next gesture / `video-size` event (last-writer-wins on the normalized rect).
         */
        fun applyAspect(of: MediaFormat) {
            if (splitMode) return // split sizing is owned by relayout()
            val vw = if (of.containsKey("crop-right") && of.containsKey("crop-left")) of.getInteger("crop-right") - of.getInteger("crop-left") + 1 else of.getInteger(MediaFormat.KEY_WIDTH)
            val vh = if (of.containsKey("crop-bottom") && of.containsKey("crop-top")) of.getInteger("crop-bottom") - of.getInteger("crop-top") + 1 else of.getInteger(MediaFormat.KEY_HEIGHT)
            if (vw <= 0 || vh <= 0) return
            videoW = vw; videoH = vh
            activity.runOnUiThread {
                refreshPipParams() // the PiP window follows the stream's aspect ratio
                val sv = surfaceView ?: return@runOnUiThread
                val parent = sv.parent as? ViewGroup ?: return@runOnUiThread
                val pw = parent.width; val ph = parent.height
                if (pw == 0 || ph == 0) return@runOnUiThread
                // Base dest rect in pixels per aspect mode, then normalize to [0..1].
                val (dw, dh) = when (aspectMode[slot]) {
                    "fill"    -> { val s = maxOf(pw.toFloat() / vw, ph.toFloat() / vh); Pair(vw * s, vh * s) }
                    "stretch" -> Pair(pw.toFloat(), ph.toFloat())
                    else      -> { val s = minOf(pw.toFloat() / vw, ph.toFloat() / vh); Pair(vw * s, vh * s) }
                }
                tnW = dw / pw
                tnH = dh / ph
                tnX = (pw - dw) / 2f / pw
                tnY = (ph - dh) / 2f / ph
                applyTransform()
                Log.i(TAG, "slot $slot video ${vw}x${vh} mode=${aspectMode[slot]} -> rect=($tnX,$tnY,$tnW,$tnH)")
            }
            // Tell JS the video size so it can map touches + drive aspect-correct zoom.
            try {
                val payload = JSObject()
                payload.put("slot", slot); payload.put("vw", vw); payload.put("vh", vh)
                trigger("video-size", payload)
            } catch (_: Exception) {}
        }

        private fun releaseCodec() {
            stopRenderThread() // join the output-drainer BEFORE releasing the codec (no race)
            try { codec?.stop() } catch (_: Exception) {}
            try { codec?.release() } catch (_: Exception) {}
            codec = null; configured = false
            // KEEP vps/sps/pps/av1SeqHeader: retaining the collected parameter sets lets the
            // very NEXT AU reconfigure a fresh codec after a decoder failure. Clearing them
            // forced recovery to wait for the next in-band parameter sets, which on the NVENC
            // host ride only inside IDR AUs (safety GOP 10 s) → black/frozen picture for up to
            // 10 s after any decoder hiccup. arm() (codec change) and release() (teardown)
            // clear them instead.
            // Reset the DIAG counters: frames queued into the OLD codec never produce output
            // from the NEW one.
            framesQueued = 0; framesOut = 0; lastDiagOut = 0; diagLastNs = 0
        }

        fun release() {
            stopAuSocket()
            stopDecoderThread()
            cannedThread?.interrupt(); cannedThread = null
            synchronized(lock) {
                releaseCodec(); mime = null
                vps = null; sps = null; pps = null; av1SeqHeader = null
            }
            surfaceView?.let { (it.parent as? ViewGroup)?.removeView(it) }
            surfaceView = null; surface = null; lastFormat = null
            voteRate = 0f
        }

        // canned clip (M3), slot 0 only
        fun playCanned() {
            val s = surface
            if (s != null) startCanned(s) else pendingCanned = true
        }

        private fun startCanned(s: Surface) {
            if (cannedThread != null) return
            val t = Thread {
                try {
                    val file = copyAssetToCache("m3_test.mp4")
                    while (!Thread.currentThread().isInterrupted) decodeOnce(file, s)
                } catch (_: InterruptedException) {} catch (e: Exception) { Log.e(TAG, "canned error", e) }
            }
            t.isDaemon = true; t.start(); cannedThread = t
        }

        private fun decodeOnce(file: File, s: Surface) {
            val ex = MediaExtractor(); ex.setDataSource(file.absolutePath)
            var track = -1; var fmt: MediaFormat? = null
            for (i in 0 until ex.trackCount) {
                val f = ex.getTrackFormat(i)
                if (f.getString(MediaFormat.KEY_MIME)?.startsWith("video/") == true) { track = i; fmt = f; break }
            }
            if (track < 0 || fmt == null) { ex.release(); return }
            ex.selectTrack(track)
            val c = MediaCodec.createDecoderByType(fmt.getString(MediaFormat.KEY_MIME)!!)
            c.configure(fmt, s, null, 0); c.start()
            // Record the size + apply aspect-fit so the canned/test clip honours aspect
            // and `getVideoSize` reports real dims (the live feed path does this in its
            // FORMAT_CHANGED branch; the canned loop has the format up-front).
            lastFormat = fmt; applyAspect(fmt)
            val info = MediaCodec.BufferInfo(); var inEos = false; var outEos = false; val startNs = System.nanoTime()
            while (!outEos && !Thread.currentThread().isInterrupted) {
                if (!inEos) {
                    val i = c.dequeueInputBuffer(10_000)
                    if (i >= 0) {
                        val n = ex.readSampleData(c.getInputBuffer(i)!!, 0)
                        if (n < 0) { c.queueInputBuffer(i, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM); inEos = true }
                        else { c.queueInputBuffer(i, 0, n, ex.sampleTime, 0); ex.advance() }
                    }
                }
                val o = c.dequeueOutputBuffer(info, 10_000)
                if (o >= 0) {
                    val wait = (info.presentationTimeUs - (System.nanoTime() - startNs) / 1000) / 1000
                    if (wait in 1..50) Thread.sleep(wait)
                    c.releaseOutputBuffer(o, info.size > 0)
                    if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) outEos = true
                }
            }
            c.stop(); c.release(); ex.release()
        }
    }

    // ---------------- shared helpers ----------------

    private fun withStart(nal: ByteArray): ByteArray {
        val out = ByteArray(4 + nal.size); out[3] = 1; System.arraycopy(nal, 0, out, 4, nal.size); return out
    }

    private fun splitAnnexB(data: ByteArray): List<ByteArray> {
        val nals = ArrayList<ByteArray>(); val n = data.size; var p = 0; var start = -1
        while (p < n) {
            val sl = startCodeLen(data, p, n)
            if (sl > 0) { if (start in 0 until p) nals.add(data.copyOfRange(start, p)); p += sl; start = p } else p++
        }
        if (start in 0 until n) nals.add(data.copyOfRange(start, n))
        return nals
    }

    private fun startCodeLen(d: ByteArray, at: Int, n: Int): Int {
        if (at + 2 < n && d[at].toInt() == 0 && d[at + 1].toInt() == 0 && d[at + 2].toInt() == 1) return 3
        if (at + 3 < n && d[at].toInt() == 0 && d[at + 1].toInt() == 0 && d[at + 2].toInt() == 0 && d[at + 3].toInt() == 1) return 4
        return 0
    }

    private fun copyAssetToCache(name: String): File {
        val out = File(activity.cacheDir, name)
        if (!out.exists() || out.length() == 0L) activity.assets.open(name).use { i -> out.outputStream().use { i.copyTo(it) } }
        return out
    }
}

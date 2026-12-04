"use client";
// Registers the <hls-video> custom element (wraps hls.js, exposes renditions to Media Chrome).
// This module only ever loads on the client — the watch page imports VideoPlayer via
// next/dynamic({ ssr: false }) — so customElements.define is never called during SSR.
import "hls-video-element";
import { useEffect, useRef } from "react";
import {
  MediaController,
  MediaControlBar,
  MediaPlayButton,
  MediaSeekBackwardButton,
  MediaSeekForwardButton,
  MediaTimeRange,
  MediaTimeDisplay,
  MediaMuteButton,
  MediaVolumeRange,
  MediaPipButton,
  MediaFullscreenButton,
  MediaPosterImage,
  MediaLoadingIndicator,
} from "media-chrome/react";
import { MediaRenditionMenu, MediaRenditionMenuButton } from "media-chrome/react/menu";
import { attachWatchedHandler, attachEndedHandler, tryAutoplay } from "@/lib/player";
import {
  buildHlsErrorBeacon,
  buildPlaybackErrorBeacon,
  HLS_ERROR_EVENT,
  type HlsErrorData,
  type HlsErrorSource,
  type PlaybackErrorBeacon,
} from "@/lib/video";

interface VideoPlayerProps {
  /** HLS master manifest (.m3u8) for public/unlisted, or a presigned MP4 for private videos. */
  streamUrl: string;
  posterUrl?: string;
  /** Fired once after 5s of playback (used for view-count + watch history). */
  onWatched?: () => void;
  /**
   * Start playback automatically on mount and whenever `streamUrl` changes. Used by the surf
   * "TV" experience, where the user's "turn on" / Next / Back clicks supply the activation the
   * browser autoplay policy requires. The watch page omits this (manual play).
   */
  autoPlay?: boolean;
  /** Fired when the video plays to its natural end — surf uses this to auto-flip to the next channel. */
  onEnded?: () => void;
  /** Video id, sent with the client-side playback-error beacon so failures can be attributed. */
  videoId?: string;
}

// Map Media Chrome's CSS variables to the app's dark/red theme. Unknown vars are harmless no-ops.
// Fire-and-forget, keepalive so it survives a navigation away from a broken video.
function sendPlaybackErrorBeacon(beacon: PlaybackErrorBeacon) {
  try {
    fetch("/api/playback-error", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(beacon),
      keepalive: true,
    }).catch(() => {});
  } catch {
    // never let telemetry break playback UI
  }
}

const THEME = {
  "--media-primary-color": "rgb(245 245 245)", // icons + text
  "--media-range-bar-color": "rgb(220 38 38)", // played progress / volume fill (red-600)
  "--media-menu-background": "rgb(23 23 23 / 0.95)", // neutral-900 menu surface
  "--media-menu-item-checked-background": "rgb(220 38 38 / 0.3)",
} as React.CSSProperties;

/**
 * In-player video UI built on Media Chrome. HLS streams play via <hls-video> (hls.js under the
 * hood, native HLS on Safari) and expose an ABR rendition menu — the ⚙ quality gear lives in the
 * control bar. Private videos arrive as a presigned MP4 and render a plain <video> (the rendition
 * menu auto-hides when there are no renditions).
 */
export default function VideoPlayer({ streamUrl, posterUrl, onWatched, autoPlay, onEnded, videoId }: VideoPlayerProps) {
  const mediaRef = useRef<HTMLVideoElement | null>(null);
  const isHls = streamUrl.endsWith(".m3u8");

  // The content CDN grants access with a cookie, and a cross-origin media request omits cookies
  // unless it is explicitly credentialed. `crossOrigin="use-credentials"` covers what the media
  // element fetches itself, but hls.js issues the manifest and segment requests through its own
  // loader, so it has to be told separately.
  //
  // Order matters, and is why `src` is assigned here rather than in the markup: the element reads its
  // config once, on the load that setting `src` triggers. Rendering `src` as an attribute starts that
  // load during mount — before any effect runs — so a config set afterwards is silently ignored and
  // every request goes out uncredentialed.
  useEffect(() => {
    const el = mediaRef.current as (HTMLVideoElement & { config?: unknown }) | null;
    if (!el || !isHls) return;
    // Both hooks, because which one is used depends on the loader hls.js selects.
    el.config = {
      xhrSetup: (xhr: XMLHttpRequest) => {
        xhr.withCredentials = true;
      },
      fetchSetup: (context: { url: string }, init: RequestInit) =>
        new Request(context.url, { ...init, credentials: "include" }),
    };
    el.setAttribute("src", streamUrl);
  }, [isHls, streamUrl]);

  // Count a view once playback passes 5s. Both <hls-video> and <video> are real media elements,
  // so the timeupdate listener is identical regardless of source type. Re-runs on source change
  // (a new surf channel) so each channel counts its own view.
  useEffect(() => {
    const el = mediaRef.current;
    if (!el || !onWatched) return;
    return attachWatchedHandler(el, onWatched);
  }, [streamUrl, onWatched]);

  // Auto-advance: fire onEnded when the clip finishes (surf flips to the next channel).
  useEffect(() => {
    const el = mediaRef.current;
    if (!el || !onEnded) return;
    return attachEndedHandler(el, onEnded);
  }, [streamUrl, onEnded]);

  // Gesture-backed autoplay on mount and on every channel flip (source swap).
  useEffect(() => {
    const el = mediaRef.current;
    if (!el || !autoPlay) return;
    tryAutoplay(el);
  }, [streamUrl, autoPlay]);

  // Client-side playback failures (hls.js fatal / MediaError) are invisible server-side — the
  // manifest + segments can all 200 yet the browser can't play (codec, CORS, manifest parse). Beacon
  // them so a CloudWatch filter/alarm can catch a spike.
  //
  // hls.js reports its own fatal errors (a refused playlist or segment, such as a CDN 403) on its
  // instance, not as a media element `error`, so those are hooked separately. `<hls-video>` creates
  // the instance before attaching media, so it exists by the forwarded `loadstart`.
  useEffect(() => {
    const el = mediaRef.current as
      | (HTMLVideoElement & { api?: HlsErrorSource | null })
      | null;
    if (!el) return;
    const onError = () => {
      sendPlaybackErrorBeacon(buildPlaybackErrorBeacon(videoId, streamUrl, el.error));
    };
    const onHlsError = (_event: string, data: HlsErrorData) => {
      if (!data.fatal) return;
      sendPlaybackErrorBeacon(buildHlsErrorBeacon(videoId, streamUrl, data));
    };
    let hooked: HlsErrorSource | null = null;
    const hookHls = () => {
      const api = el.api;
      if (!api || api === hooked) return;
      hooked?.off(HLS_ERROR_EVENT, onHlsError);
      api.on(HLS_ERROR_EVENT, onHlsError);
      hooked = api;
    };
    el.addEventListener("error", onError);
    el.addEventListener("loadstart", hookHls);
    return () => {
      el.removeEventListener("error", onError);
      el.removeEventListener("loadstart", hookHls);
      hooked?.off(HLS_ERROR_EVENT, onHlsError);
    };
  }, [streamUrl, videoId]);

  return (
    <MediaController
      className="w-full aspect-video bg-black rounded-lg overflow-hidden"
      style={THEME}
    >
      {isHls ? (
        <hls-video ref={mediaRef} slot="media" crossOrigin="use-credentials" playsInline />
      ) : (
        <video ref={mediaRef} slot="media" src={streamUrl} crossOrigin="" playsInline />
      )}
      {posterUrl ? <MediaPosterImage slot="poster" src={posterUrl} /> : null}
      <MediaLoadingIndicator slot="centered-chrome" noAutohide />
      {/* The menu must come BEFORE the control bar. Both render into the controller's bottom
          region; a closed menu still reserves layout space, so placing it after the control bar
          pushes the bar up off the bottom. Before it, the (invisible, click-through) reserved space
          sits above the bottom-pinned bar and the menu pops up into it. */}
      <MediaRenditionMenu hidden anchor="auto" />
      <MediaControlBar>
        <MediaPlayButton />
        <MediaSeekBackwardButton seekOffset={10} />
        <MediaSeekForwardButton seekOffset={10} />
        <MediaTimeRange />
        <MediaTimeDisplay showDuration />
        <MediaMuteButton />
        <MediaVolumeRange />
        <MediaRenditionMenuButton />
        <MediaPipButton />
        <MediaFullscreenButton />
      </MediaControlBar>
    </MediaController>
  );
}

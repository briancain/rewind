// Video playback readiness, derived from the catalog `status` and whether streaming has issued a
// URL yet. Kept pure (no React) so it unit-tests without rendering the watch page.
//
// A freshly-uploaded video is `draft` -> `processing` until the transcode pipeline publishes it;
// during that window streaming returns 409 (no manifest/asset yet), so `hasStreamUrl` is false.
// Previously the watch page checked `status === "pending"`, which is not a real status (the
// lifecycle is draft/processing/published/failed/deleted) — so that branch was dead and readiness
// leaned entirely on `hasStreamUrl`.

import { ApiError } from "@/lib/api";

export type PlaybackState = "failed" | "processing" | "ready";

export function playbackState(
  status: string | undefined,
  hasStreamUrl: boolean
): PlaybackState {
  if (status === "failed") return "failed";
  if (!hasStreamUrl || status === "draft" || status === "processing") {
    return "processing";
  }
  return "ready";
}

// Whether the watch page should keep polling streaming for a URL: the video isn't failed/deleted
// and we don't have a URL yet.
export function shouldPollForReadiness(
  status: string | undefined,
  hasStreamUrl: boolean
): boolean {
  if (hasStreamUrl) return false;
  if (status === "failed" || status === "deleted") return false;
  return true;
}

// Client-side playback failure beacon. Even when streaming/CloudFront return 200s, playback can
// still fail in the browser (hls.js fatal error, unsupported codec, CORS on segments, manifest
// parse) — invisible server-side. VideoPlayer POSTs this payload to /api/playback-error on the
// media element's `error` event and on fatal hls.js errors; the route handler logs it so a CloudWatch filter/alarm can catch
// a spike. Kept pure + bounded (message truncated) so it unit-tests and can't be abused to emit
// unbounded log volume.
export interface PlaybackErrorBeacon {
  video_id: string;
  is_hls: boolean;
  error_code: number | null;
  message: string;
}

export function buildPlaybackErrorBeacon(
  videoId: string | undefined,
  streamUrl: string,
  mediaError: { code?: number; message?: string } | null | undefined
): PlaybackErrorBeacon {
  const raw = mediaError?.message?.trim();
  return {
    video_id: videoId && videoId.trim() !== "" ? videoId : "unknown",
    is_hls: streamUrl.endsWith(".m3u8"),
    error_code: typeof mediaError?.code === "number" ? mediaError.code : null,
    message: (raw && raw.length > 0 ? raw : "playback error").slice(0, 200),
  };
}

// hls.js reports a refused playlist or segment (for example a CDN 403) as a fatal error on its own
// instance, not as a media element error, so VideoPlayer listens for it separately. The event name
// is hls.js's `Hls.Events.ERROR`, spelled out so the app needn't import hls.js directly.
export const HLS_ERROR_EVENT = "hlsError";

export interface HlsErrorData {
  fatal?: boolean;
  type?: string;
  details?: string;
  response?: { code?: number };
}

export interface HlsErrorSource {
  on(event: string, handler: (event: string, data: HlsErrorData) => void): void;
  off(event: string, handler: (event: string, data: HlsErrorData) => void): void;
}

// The beacon for a fatal hls.js error: its type, details and HTTP status in the message, and the
// HTTP status as the code when there is one.
export function buildHlsErrorBeacon(
  videoId: string | undefined,
  streamUrl: string,
  data: HlsErrorData
): PlaybackErrorBeacon {
  const status = typeof data.response?.code === "number" ? data.response.code : undefined;
  const parts = ["hls", data.type, data.details, status === undefined ? undefined : String(status)];
  return buildPlaybackErrorBeacon(videoId, streamUrl, {
    code: status,
    message: parts.filter((p) => p !== undefined && p !== "").join(" "),
  });
}

// What catalog said about a video on the watch page: "unavailable" is its 404 (missing, deleted, or
// private to someone else, deliberately one answer); "error" is anything else, worth a retry.
export type LoadState = "loading" | "ok" | "unavailable" | "error";

export function loadStateFor(err: unknown): LoadState {
  return err instanceof ApiError && err.status === 404 ? "unavailable" : "error";
}

// A guard behind catalog's own check: a private video is shown only to its owner, so a catalog that
// still returns private records (an old pod, a rollback) can't put one on screen.
export function hiddenFrom(
  meta: { visibility: string; channel_id: string },
  userId: string | undefined
): boolean {
  return meta.visibility === "private" && userId !== meta.channel_id;
}

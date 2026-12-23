// The "up next" rail on the watch page. The rail is optional: any error, any answer that isn't a
// 200 with videos, or a slow one renders nothing, and the rest of the page never waits for it.

import { svc } from "@/lib/api";

/** The browser gives up on the rail after this long. */
export const RAIL_TIMEOUT_MS = 2000;
export const RAIL_LIMIT = 12;

export interface RailVideo {
  video_id: string;
  channel_id: string;
  title: string;
  thumbnail_url: string | null;
  duration_seconds: number | null;
  created_at: string;
  views?: number;
  reason: "channel" | "trending" | "recent";
}

/** The rail's videos, or none for anything that isn't a well-formed answer. */
export function railVideos(body: unknown, anchor: string): RailVideo[] {
  if (!body || typeof body !== "object") return [];
  const videos = (body as { videos?: unknown }).videos;
  if (!Array.isArray(videos)) return [];
  return videos.filter(
    (v): v is RailVideo =>
      !!v &&
      typeof v === "object" &&
      typeof (v as RailVideo).video_id === "string" &&
      (v as RailVideo).video_id !== "" &&
      (v as RailVideo).video_id !== anchor &&
      typeof (v as RailVideo).title === "string" &&
      typeof (v as RailVideo).channel_id === "string"
  );
}

/** Ask for the rail. Never throws: failures are an empty rail. */
export async function fetchRail(anchor: string, signal?: AbortSignal): Promise<RailVideo[]> {
  const timeout = AbortSignal.timeout(RAIL_TIMEOUT_MS);
  const combined = signal ? AbortSignal.any([signal, timeout]) : timeout;
  try {
    const body = await svc<unknown>(
      "recommendations",
      `/recommendations?video_id=${encodeURIComponent(anchor)}&limit=${RAIL_LIMIT}`,
      { signal: combined }
    );
    return railVideos(body, anchor);
  } catch {
    return [];
  }
}

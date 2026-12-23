"use client";
import { useEffect, useState } from "react";
import Link from "next/link";
import { Thumbnail } from "@/components/Thumbnail";
import { fetchDisplayNames } from "@/lib/batch";
import { formatDuration } from "@/lib/format";
import { fetchRail, type RailVideo } from "@/lib/recommendations";

// "Up next" for one video. Renders nothing until it has videos, and nothing at all on any error,
// so a slow or broken recommendations service never shows on the watch page. Space is reserved
// while it loads so the comments below don't jump.
export default function UpNext({ videoId }: { videoId: string }) {
  const [videos, setVideos] = useState<RailVideo[] | null>(null);
  const [names, setNames] = useState<Record<string, string>>({});

  useEffect(() => {
    const controller = new AbortController();
    setVideos(null);
    fetchRail(videoId, controller.signal).then((v) => {
      if (controller.signal.aborted) return;
      setVideos(v);
      fetchDisplayNames(v.map((x) => x.channel_id))
        .then((n) => !controller.signal.aborted && setNames(n))
        .catch(() => {});
    });
    return () => controller.abort();
  }, [videoId]);

  if (videos === null) return <div className="mt-8 h-40" aria-hidden />;
  if (videos.length === 0) return null;

  return (
    <section className="mt-8">
      <h2 className="font-bold mb-3">Up next</h2>
      <div className="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-4 gap-3">
        {videos.map((v) => (
          <Link key={v.video_id} href={`/watch/${v.video_id}`} className="group">
            <div className="relative aspect-video bg-neutral-900 rounded overflow-hidden">
              <Thumbnail videoId={v.video_id} iconSize="text-2xl" hasThumbnail={!!v.thumbnail_url} />
              {v.duration_seconds ? (
                <span className="absolute bottom-1 right-1 text-xs bg-black/80 px-1 rounded">
                  {formatDuration(v.duration_seconds)}
                </span>
              ) : null}
            </div>
            <p className="text-sm font-medium mt-1 line-clamp-2 group-hover:underline">{v.title}</p>
            <p className="text-xs text-neutral-500">
              {names[v.channel_id] || ""}
              {typeof v.views === "number" ? `${names[v.channel_id] ? " · " : ""}${v.views} views` : ""}
            </p>
          </Link>
        ))}
      </div>
    </section>
  );
}

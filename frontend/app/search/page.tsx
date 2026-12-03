"use client";
import { useEffect, useState, Suspense } from "react";
import { useSearchParams } from "next/navigation";
import { svc } from "@/lib/api";
import { fetchDisplayNames, fetchStats, type VideoStats } from "@/lib/batch";
import { formatDuration, timeAgo } from "@/lib/format";
import { resolveSearchView } from "@/lib/search";
import { Thumbnail } from "@/components/Thumbnail";
import Link from "next/link";

interface VideoResult { video_id: string; title: string; description: string; channel_id: string; }

function SearchResultCard({ video, channelName, views }: { video: VideoResult; channelName?: string; views?: number }) {
  const [createdAt, setCreatedAt] = useState("");
  const [duration, setDuration] = useState<number | null>(null);

  useEffect(() => {
    svc<{ created_at: string; duration_seconds?: number }>("catalog", `/videos/${video.video_id}`)
      .then((v) => { setCreatedAt(v.created_at); if (v.duration_seconds) setDuration(v.duration_seconds); })
      .catch(() => {});
  }, [video.video_id]);

  return (
    <Link href={`/watch/${video.video_id}`} className="flex gap-4 bg-neutral-900 rounded-lg p-3 hover:ring-1 hover:ring-red-500">
      <div className="w-48 aspect-video bg-neutral-800 rounded shrink-0 overflow-hidden relative">
        <Thumbnail videoId={video.video_id} iconSize="text-2xl" />
        {duration && (
          <span className="absolute bottom-1 right-1 bg-black/80 text-white text-xs px-1 rounded">
            {formatDuration(duration)}
          </span>
        )}
      </div>
      <div>
        <p className="font-medium">{video.title}</p>
        <p className="text-sm text-neutral-400 mt-1">{channelName || "..."}</p>
        <p className="text-xs text-neutral-500 mt-0.5">
          {views !== undefined ? `${views} views` : ""}{views !== undefined && createdAt && " • "}{createdAt && timeAgo(createdAt)}
        </p>
        <p className="text-sm text-neutral-500 mt-1 line-clamp-2">{video.description}</p>
      </div>
    </Link>
  );
}

function SearchResults() {
  const searchParams = useSearchParams();
  const view = resolveSearchView(searchParams.get("q"), searchParams.get("tag"));
  const [results, setResults] = useState<VideoResult[]>([]);
  const [total, setTotal] = useState(0);
  const [names, setNames] = useState<Record<string, string>>({});
  const [stats, setStats] = useState<Record<string, VideoStats>>({});

  useEffect(() => {
    if (!view.path) return;
    setResults([]);
    setTotal(0);
    svc<{ results: VideoResult[]; total: number }>("search", view.path)
      .then((r) => {
        setResults(r.results);
        setTotal(r.total);
        // One request each for every result's channel name and view count.
        fetchDisplayNames(r.results.map((v) => v.channel_id)).then(setNames).catch(() => {});
        fetchStats(r.results.map((v) => v.video_id)).then(setStats).catch(() => {});
      })
      .catch(() => {});
  }, [view.path]);

  if (view.mode === "empty") {
    return <p className="text-neutral-400">Enter a search term to find videos.</p>;
  }

  return (
    <div>
      <h1 className="text-2xl font-bold mb-2">{view.heading}</h1>
      <p className="text-sm text-neutral-400 mb-6">{total} results</p>
      <div className="space-y-4">
        {results.map((v) => (
          <SearchResultCard
            key={v.video_id}
            video={v}
            channelName={names[v.channel_id]}
            views={stats[v.video_id]?.views}
          />
        ))}
      </div>
      {results.length === 0 && <p className="text-neutral-400">{view.emptyMessage}</p>}
    </div>
  );
}

export default function SearchPage() {
  return (
    <Suspense fallback={<p className="text-neutral-400">Loading...</p>}>
      <SearchResults />
    </Suspense>
  );
}

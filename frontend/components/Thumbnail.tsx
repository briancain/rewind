"use client";
import { useEffect, useState } from "react";
import { svc } from "@/lib/api";

// `hasThumbnail` false (catalog says the video has none) skips the streaming call, which would only
// answer 404 and count toward the missing-thumbnail alarm.
export function Thumbnail({
  videoId,
  iconSize = "text-4xl",
  hasThumbnail = true,
}: {
  videoId: string;
  iconSize?: string;
  hasThumbnail?: boolean;
}) {
  const [src, setSrc] = useState("");
  useEffect(() => {
    setSrc("");
    if (!hasThumbnail) return;
    svc<{ url: string }>("streaming", `/videos/${videoId}/thumbnail-url`)
      .then((r) => setSrc(r.url))
      .catch(() => {});
  }, [videoId, hasThumbnail]);

  if (!src) return <div className="w-full h-full flex items-center justify-center"><span className={iconSize}>▶</span></div>;
  return <img src={src} alt="" className="w-full h-full object-cover" />;
}

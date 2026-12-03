// Batched lookups for list pages. A page that shows many videos or comments resolves every channel
// name and every stats row with one request per kind (`GET /users?ids=` on identity,
// `GET /stats?ids=` on social) instead of one request per card or comment.
//
// The pure helpers (`uniqueIds`, `chunk`, `idsQuery`) are split from the fetches so they unit-test
// without a network (see __tests__/batch.test.ts).

import { svc } from "@/lib/api";

/** The most ids one batch request may name. Matches the services' limit (one DynamoDB call). */
export const MAX_BATCH_IDS = 100;

export interface VideoStats {
  video_id: string;
  likes: number;
  dislikes: number;
  views: number;
  comment_count: number;
}

/** Distinct, non-blank ids in first-seen order. */
export function uniqueIds(ids: readonly (string | null | undefined)[]): string[] {
  return [...new Set(ids.filter((id): id is string => !!id && id.trim() !== ""))];
}

/** Split into groups of at most `size`. */
export function chunk<T>(items: readonly T[], size: number): T[][] {
  const out: T[][] = [];
  for (let i = 0; i < items.length; i += size) out.push(items.slice(i, i + size));
  return out;
}

/** `?ids=a,b,c` with each id encoded, so an id can't add a separator or another parameter. */
export function idsQuery(ids: readonly string[]): string {
  return `?ids=${ids.map(encodeURIComponent).join(",")}`;
}

/** Run one request per group of ids, in parallel, and merge the results into one map by id. */
async function batched<T>(
  ids: readonly (string | null | undefined)[],
  fetchGroup: (group: string[]) => Promise<T[]>,
  idOf: (item: T) => string
): Promise<Record<string, T>> {
  const groups = chunk(uniqueIds(ids), MAX_BATCH_IDS);
  const results = await Promise.all(groups.map(fetchGroup));
  const byId: Record<string, T> = {};
  for (const item of results.flat()) byId[idOf(item)] = item;
  return byId;
}

/** Display names by user id. Unknown users are absent from the map. */
export async function fetchDisplayNames(
  userIds: readonly (string | null | undefined)[]
): Promise<Record<string, string>> {
  const users = await batched(
    userIds,
    async (group) =>
      (await svc<{ users: { user_id: string; display_name: string }[] }>(
        "identity",
        `/users${idsQuery(group)}`
      )).users,
    (u) => u.user_id
  );
  return Object.fromEntries(Object.entries(users).map(([id, u]) => [id, u.display_name]));
}

/** Stats by video id. Every requested video gets an entry (zeros if it has no activity yet). */
export async function fetchStats(
  videoIds: readonly (string | null | undefined)[]
): Promise<Record<string, VideoStats>> {
  return batched(
    videoIds,
    async (group) =>
      (await svc<{ stats: VideoStats[] }>("social", `/stats${idsQuery(group)}`)).stats,
    (s) => s.video_id
  );
}

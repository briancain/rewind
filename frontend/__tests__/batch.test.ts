jest.mock("@/lib/api", () => ({ svc: jest.fn() }));

import { svc } from "@/lib/api";
import { chunk, fetchDisplayNames, fetchStats, idsQuery, MAX_BATCH_IDS, uniqueIds } from "@/lib/batch";

const mockSvc = svc as jest.Mock;

describe("batch helpers", () => {
  it("uniqueIds drops blanks and duplicates, keeping first-seen order", () => {
    expect(uniqueIds(["b", "", "a", null, "b", " ", undefined, "c"])).toEqual(["b", "a", "c"]);
  });

  it("chunk splits into groups of at most size", () => {
    expect(chunk([1, 2, 3, 4, 5], 2)).toEqual([[1, 2], [3, 4], [5]]);
    expect(chunk([], 2)).toEqual([]);
  });

  it("idsQuery encodes each id so it can't inject a separator or parameter", () => {
    expect(idsQuery(["a", "b,c", "d&x=1"])).toBe("?ids=a,b%2Cc,d%26x%3D1");
  });
});

describe("fetchDisplayNames", () => {
  beforeEach(() => mockSvc.mockReset());

  it("makes one identity call for all distinct ids and maps names by id", async () => {
    mockSvc.mockResolvedValue({
      users: [
        { user_id: "u1", display_name: "Alice" },
        { user_id: "u2", display_name: "Bob" },
      ],
    });
    const names = await fetchDisplayNames(["u1", "u2", "u1"]);
    expect(mockSvc).toHaveBeenCalledTimes(1);
    expect(mockSvc).toHaveBeenCalledWith("identity", "/users?ids=u1,u2");
    expect(names).toEqual({ u1: "Alice", u2: "Bob" });
  });

  it("makes no call when there are no ids", async () => {
    expect(await fetchDisplayNames([])).toEqual({});
    expect(mockSvc).not.toHaveBeenCalled();
  });

  it("splits more ids than one request allows into several calls", async () => {
    mockSvc.mockResolvedValue({ users: [] });
    const ids = Array.from({ length: MAX_BATCH_IDS + 1 }, (_, i) => `u${i}`);
    await fetchDisplayNames(ids);
    expect(mockSvc).toHaveBeenCalledTimes(2);
  });
});

describe("fetchStats", () => {
  beforeEach(() => mockSvc.mockReset());

  it("makes one social call and maps stats by video id", async () => {
    const s1 = { video_id: "v1", likes: 1, dislikes: 0, views: 7, comment_count: 2 };
    const s2 = { video_id: "v2", likes: 0, dislikes: 0, views: 0, comment_count: 0 };
    mockSvc.mockResolvedValue({ stats: [s1, s2] });
    const stats = await fetchStats(["v1", "v2"]);
    expect(mockSvc).toHaveBeenCalledWith("social", "/stats?ids=v1,v2");
    expect(stats).toEqual({ v1: s1, v2: s2 });
  });
});

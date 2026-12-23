import { fetchRail, railVideos } from "@/lib/recommendations";
import { svc } from "@/lib/api";

jest.mock("@/lib/api", () => ({ svc: jest.fn() }));
const mockSvc = svc as jest.MockedFunction<typeof svc>;

const card = (id: string) => ({
  video_id: id,
  channel_id: "ch",
  title: `t ${id}`,
  thumbnail_url: null,
  duration_seconds: 12,
  created_at: "2026-12-01T00:00:00Z",
  reason: "trending",
});

describe("railVideos", () => {
  it("keeps well-formed videos and drops the anchor", () => {
    const got = railVideos({ videos: [card("a"), card("b"), { video_id: 5 }, null] }, "a");
    expect(got.map((v) => v.video_id)).toEqual(["b"]);
  });

  it.each([null, undefined, "x", 3, {}, { videos: "x" }])("treats %p as an empty rail", (body) => {
    expect(railVideos(body, "a")).toEqual([]);
  });
});

describe("fetchRail", () => {
  beforeEach(() => mockSvc.mockReset());

  it("asks recommendations for the anchor with a timeout", async () => {
    mockSvc.mockResolvedValue({ videos: [card("b")], degraded: false });
    const got = await fetchRail("a b");
    expect(got.map((v) => v.video_id)).toEqual(["b"]);
    const [service, path, options] = mockSvc.mock.calls[0];
    expect(service).toBe("recommendations");
    expect(path).toBe("/recommendations?video_id=a%20b&limit=12");
    expect(options?.signal).toBeDefined();
  });

  it("turns any failure into an empty rail", async () => {
    mockSvc.mockRejectedValue(new Error("catalog unavailable"));
    await expect(fetchRail("a")).resolves.toEqual([]);
  });
});

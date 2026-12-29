#!/usr/bin/env python3
"""Draws the SVG behind docs/diagrams/architecture.png: one Region of Rewind as deployed, with the
global pieces both Regions share.

Usage: python docs/diagrams/make.py [out.svg]. Needs only the `diagrams` package, for its official
AWS, Kubernetes and project icon PNGs. docs/architecture.md says how to render the PNG and which
commit the labels were checked against.
"""

import base64
import html
import pathlib
import sys

import diagrams

ICONS = pathlib.Path(diagrams.__file__).resolve().parent.parent / "resources"

INK = "#232F3E"
GREY = "#545B64"
ORANGE = "#FF9900"
FONT = "Amazon Ember, Helvetica Neue, Arial, sans-serif"
MONO = "Menlo, Consolas, monospace"
TILE = 56
POD = 46

# stroke, fill, dash
GROUPS = {
    "cloud": ("#232F3E", "none", ""),
    "outside": ("#545B64", "none", "2 3"),
    "global": ("#545B64", "none", "6 4"),
    "region": ("#00A4A6", "none", "6 4"),
    "vpc": ("#8C4FFF", "none", ""),
    "eks": ("#ED7100", "#FFF8F0", ""),
    "ns": ("#7D8998", "#FFFFFF", "5 4"),
    "note": ("#AAB7B8", "#FAFAFA", ""),
}


def esc(text):
    return html.escape(text, quote=True)


class Svg:
    def __init__(self, width, height):
        self.width, self.height = width, height
        self.parts = []
        self.icons = {}

    def icon(self, name):
        if name not in self.icons:
            data = (ICONS / name).read_bytes()
            self.icons[name] = "data:image/png;base64," + base64.b64encode(data).decode()
        return self.icons[name]

    def image(self, x, y, size, name):
        self.parts.append(
            f'<image x="{x}" y="{y}" width="{size}" height="{size}" href="{self.icon(name)}"/>'
        )

    def text(self, x, y, value, size=13, color=INK, weight="normal", anchor="middle",
             italic=False, font=FONT):
        style = ' font-style="italic"' if italic else ""
        self.parts.append(
            f'<text x="{x}" y="{y}" font-family="{font}" font-size="{size}" fill="{color}" '
            f'font-weight="{weight}" text-anchor="{anchor}"{style} xml:space="preserve">'
            f"{esc(value)}</text>"
        )

    def group(self, x, y, w, h, label, kind, right=False, size=14):
        stroke, fill, dash = GROUPS[kind]
        dashes = f' stroke-dasharray="{dash}"' if dash else ""
        self.parts.append(
            f'<rect x="{x}" y="{y}" width="{w}" height="{h}" fill="{fill}" stroke="{stroke}" '
            f'stroke-width="1.5"{dashes} rx="2"/>'
        )
        if label:
            if right:
                self.text(x + w - 10, y + 20, label, size=size, color=stroke, weight="bold",
                          anchor="end")
            else:
                self.text(x + 10, y + 20, label, size=size, color=stroke, weight="bold",
                          anchor="start")

    def tile(self, cx, top, icon, title, *sub, size=TILE):
        """An icon with a bold name and grey lines under it. Returns the icon's centre y."""
        self.image(cx - size / 2, top, size, icon)
        self.text(cx, top + size + 17, title, size=13, weight="bold")
        for i, line in enumerate(sub):
            self.text(cx, top + size + 32 + 14 * i, line, size=11.5, color=GREY)
        return top + size / 2

    def pod(self, cx, top, icon, title, *sub):
        return self.tile(cx, top, icon, title, *sub, size=POD)

    def arrow(self, points, label=None, at=None, dashed=False, both=False, anchor="middle"):
        path = " ".join(f"{x},{y}" for x, y in points)
        dash = ' stroke-dasharray="5 4"' if dashed else ""
        start = ' marker-start="url(#head)"' if both else ""
        self.parts.append(
            f'<polyline points="{path}" fill="none" stroke="{INK}" stroke-width="1.5"{dash}'
            f'{start} marker-end="url(#head)"/>'
        )
        if label:
            lines = label if isinstance(label, list) else [label]
            lx, ly = at
            for i, line in enumerate(lines):
                self.text(lx, ly + 14 * i, line, size=11.5, color=GREY, italic=True,
                          anchor=anchor)

    def note(self, x, y, w, lines, title=None):
        h = 14 * len(lines) + (34 if title else 16)
        self.group(x, y, w, h, None, "note")
        ty = y + 18
        if title:
            self.text(x + 10, ty, title, size=12, weight="bold", anchor="start")
            ty += 18
        for i, line in enumerate(lines):
            self.text(x + 10, ty + 14 * i, line, size=11, color=INK, anchor="start", font=MONO)
        return h

    def write(self, path, title, subtitle):
        head = (
            f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {self.width} {self.height}" '
            f'width="{self.width}" height="{self.height}">'
            '<defs><marker id="head" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" '
            'markerHeight="7" orient="auto-start-reverse">'
            f'<path d="M0,0 L10,5 L0,10 z" fill="{INK}"/></marker></defs>'
            f'<rect width="{self.width}" height="{self.height}" fill="#FFFFFF"/>'
            f'<rect x="0" y="0" width="{self.width}" height="6" fill="{ORANGE}"/>'
        )
        self.text(24, 38, title, size=22, weight="bold", anchor="start")
        self.text(24, 60, subtitle, size=13, color=GREY, anchor="start")
        pathlib.Path(path).write_text(head + "".join(self.parts) + "</svg>\n")


W, H = 2400, 1830


def architecture(out):
    s = Svg(W, H)

    # ---------------- Outside AWS ----------------
    s.group(20, 80, 190, H - 100, "Outside AWS", "outside")
    viewer_y = s.tile(115, 150, "aws/general/users.png", "Viewers", "browser: pages, API",
                      "calls, HLS playback")
    idp_y = s.tile(115, 880, "aws/general/client.png", "Identity provider", "OIDC sign-in for",
                   "the one hostname")

    s.group(230, 80, 2150, H - 100, "AWS Cloud: one account", "cloud", right=True)

    # ---------------- Global and account-wide ----------------
    s.group(250, 112, 2110, 208, "Global and account-wide", "global")
    s.tile(420, 150, "aws/network/route-53.png", "Route 53",
           "latency record per Region,", "drops a Region whose", "/api/health check fails")
    s.tile(980, 150, "aws/database/dynamodb.png", "DynamoDB Global Tables",
           "12 tables (users, videos, ...),", "replica in each Region,", "streams on")
    s.tile(1400, 150, "aws/management/cloudwatch.png", "CloudWatch",
           "dashboard of both Regions;", "us-east-1: CDN and Route 53", "alarms -> SNS")
    cf_y = s.tile(1820, 150, "aws/network/cloudfront.png", "CloudFront cdn.<domain>",
                  "signed cookie per video;", "origin group: us-west-2,",
                  "us-east-2 on 403, 404, 5xx")
    s.group(2030, 126, 315, 180, "Region us-east-2", "region")
    s.tile(2187, 160, "aws/compute/elastic-kubernetes-service.png", "The same regional stack",
           "own cluster, queues, buckets,", "index, broker and cache")
    s.arrow([(1850, cf_y), (2158, cf_y)], "failover origin", (1990, cf_y - 8))
    s.arrow([(143, viewer_y), (390, viewer_y)], "DNS lookup", (266, viewer_y - 8))
    # Playback goes straight to the CDN, above the global box.
    s.arrow([(140, 152), (140, 100), (1820, 100), (1820, 148)])
    s.text(960, 94, "HLS playlists and segments, with the signed cookie streaming set",
           size=11.5, color=GREY, italic=True)

    # ---------------- Region ----------------
    s.group(250, 340, 2110, H - 370,
            "Region us-west-2 (us-east-2 runs the same stack; no calls cross Regions)", "region")

    waf_y = s.tile(330, 624, "aws/security/waf.png", "AWS WAF", "rate limits,", "managed rules")
    s.arrow([(160, viewer_y + 92), (160, waf_y), (302, waf_y)])
    s.text(166, waf_y - 40, "HTTPS", size=11.5, color=GREY, italic=True, anchor="start")
    s.text(166, waf_y - 26, "<domain>", size=11.5, color=GREY, italic=True, anchor="start")

    s.group(430, 370, 1760, 770, "VPC: 3 AZs, private subnets for the cluster", "vpc",
            right=True)
    alb_y = s.tile(520, 624, "aws/network/elastic-load-balancing.png", "ALB",
                   "OIDC sign-in,", "then frontend", "pods only")
    s.arrow([(358, waf_y), (492, alb_y)])
    s.arrow([(520, 752), (520, idp_y), (143, idp_y)], "OIDC sign-in", (330, idp_y - 8))

    os_y = s.tile(1550, 392, "aws/analytics/amazon-opensearch-service.png", "OpenSearch",
                  "one t3.medium node, VPC only")
    s.tile(2060, 392, "aws/network/nat-gateway.png", "NAT gateway",
           "one; S3 and DynamoDB use", "gateway endpoints")

    # ---------------- EKS cluster ----------------
    s.group(620, 530, 1550, 590,
            "EKS Auto Mode cluster rewind-dev: Kubernetes 1.37, arm64 nodes in 3 AZs, "
            "Istio sidecars with STRICT mTLS", "eks")
    deploy = "k8s/compute/deploy.png"
    cron = "k8s/compute/cronjob.png"
    sts = "k8s/compute/sts.png"
    nh = 160

    # Row A: request-serving services.
    ra = 572
    pa = ra + 38
    s.group(640, ra, 190, nh, "web", "ns", right=True, size=12)
    fe_y = s.pod(735, pa, deploy, "frontend", "Next.js; proxies", "/api/svc/<service>")
    s.group(845, ra, 190, nh, "accounts", "ns", right=True, size=12)
    s.pod(940, pa, deploy, "identity", "sessions, invites,", "introspection")
    s.group(1050, ra, 600, nh, "discovery", "ns", right=True, size=12)
    s.pod(1150, pa, deploy, "video-catalog", "metadata, feed,", "?ids= public check")
    s.pod(1350, pa, deploy, "recommendations", "up next rail,", "anonymous")
    s.pod(1550, pa, deploy, "search", "queries OpenSearch;", "indexes from SQS FIFO")
    s.group(1665, ra, 190, nh, "engagement", "ns", right=True, size=12)
    s.pod(1760, pa, deploy, "social", "comments, likes,", "views, history")
    s.group(1870, ra, 285, nh, "cache", "ns", right=True, size=12)
    s.pod(2012, pa, sts, "Valkey", "Sentinel + HAProxy;", "identity, catalog cache")
    s.arrow([(758, fe_y), (917, fe_y)])
    s.text(838, fe_y - 24, "to every", size=11.5, color=GREY, italic=True)
    s.text(838, fe_y - 10, "backend", size=11.5, color=GREY, italic=True)
    s.arrow([(1550, pa), (1550, os_y + 62)], "SigV4", (1558, 522), anchor="start")

    # Row B: platform pieces.
    rb = ra + nh + 18
    pb = rb + 38
    s.group(640, rb, 300, nh, "messaging", "ns", right=True, size=12)
    s.pod(790, pb, "onprem/queue/rabbitmq.png", "RabbitMQ 4.4", "3 nodes; exchange",
          "rewind.events")
    s.group(955, rb, 560, nh, "monitoring", "ns", right=True, size=12)
    s.pod(1050, pb, "onprem/monitoring/prometheus.png", "Prometheus", "2 replicas, scrapes",
          "every pod on :9102")
    s.pod(1240, pb, "onprem/monitoring/grafana.png", "Grafana", "+ Alertmanager:",
          "critical -> SNS")
    s.pod(1420, pb, cron, "canary", "shallow hourly,", "deep daily")
    s.group(1530, rb, 300, nh, "istio-system", "ns", right=True, size=12)
    s.pod(1680, pb, "onprem/network/istio.png", "istiod 1.32", "2 replicas, revision",
          "tag prod-stable")
    s.group(1845, rb, 310, nh, "rabbitmq-system, cert-manager", "ns", right=True, size=11)
    s.pod(2000, pb, deploy, "operators", "RabbitMQ cluster and", "topology operators")

    # Row C: media and data workers.
    rc = rb + nh + 18
    pc = rc + 38
    s.group(640, rc, 1010, nh, "media", "ns", right=True, size=12)
    up_x, tc_x, st_x, dc_x = 700, 950, 1360, 1545
    s.pod(up_x, pc, deploy, "upload", "presigns multipart,", "owner only")
    s.pod(tc_x, pc, deploy, "transcode", "jobs + completions", "consumers")
    s.pod(1150, pc, cron, "reconcile CronJobs", "stuck transcodes,", "unreclaimed deletes")
    s.pod(st_x, pc, deploy, "streaming", "stream-url + cookie;", "private: presigned MP4")
    s.pod(dc_x, pc, deploy, "delete-cleanup", "cascade delete,", "+ CDN invalidation")
    s.group(1665, rc, 490, nh, "data", "ns", right=True, size=12)
    ai_x, tr_x = 1820, 2080
    s.pod(ai_x, pc, deploy, "analytics-ingest", "queue -> Firehose,", "acks after accept")
    s.pod(tr_x, pc, cron, "trending", "nightly Athena query", "-> trending table")
    pb_ = pc + 108  # below the pod labels

    # Every service owns its tables in the Global Tables.
    s.arrow([(1000, 530), (1000, 272)], ["each service reads and", "writes its own tables"],
            (1010, 470), anchor="start")

    # ---------------- Regional services, row 1: media and data ----------------
    b1 = 1250
    s.tile(680, b1, "aws/storage/simple-storage-service-s3-bucket.png", "S3 raw",
           "raw/<id>/, expires", "after 30 days")
    jobs_y = s.tile(800, b1, "aws/integration/simple-queue-service-sqs-queue.png", "SQS",
                    "transcode-jobs", "+ DLQ")
    s.tile(920, b1, "aws/integration/simple-queue-service-sqs-queue.png", "SQS",
           "completions", "+ 2 DLQs")
    mc_y = s.tile(1060, b1, "aws/media/elemental-mediaconvert.png", "MediaConvert",
                  "HLS ABR, MP4,", "thumbnail")
    eb_y = s.tile(1200, b1, "aws/integration/eventbridge-rule.png", "EventBridge rule",
                  "job COMPLETE", "or ERROR")
    vid_y = s.tile(1360, b1, "aws/storage/simple-storage-service-s3-bucket-with-objects.png",
                   "S3 videos", "hls/ mp4/ thumbnails/;", "two-way CRR")
    fh_y = s.tile(ai_x, b1, "aws/analytics/kinesis-data-firehose.png", "Data Firehose",
                  "Parquet, 300 s buffer")
    s.tile(1965, b1, "aws/storage/simple-storage-service-s3-bucket.png", "S3 lake",
           "events/dt=YYYY-MM-DD/")
    s.tile(2130, b1, "aws/analytics/athena.png", "Athena + Glue", "workgroup with a",
           "1 GB scan cap")

    lab = dict(size=11.5, color=GREY, italic=True)
    # upload: parts go straight to S3, then one transcode job per upload.
    s.arrow([(680, pb_), (680, b1 - 2)])
    s.text(674, 1190, "presigned", anchor="end", **lab)
    s.text(674, 1204, "part PUTs", anchor="end", **lab)
    s.arrow([(720, pb_), (720, 1200), (790, 1200), (790, b1 - 2)])
    s.text(726, 1194, "enqueue", anchor="start", **lab)
    # transcode: receive the job, submit it, receive the completion.
    s.arrow([(810, b1), (810, 1165), (935, 1165), (935, pb_)])
    s.text(818, 1159, "receive", anchor="start", **lab)
    s.arrow([(965, pb_), (965, 1140), (1060, 1140), (1060, b1 - 2)])
    s.text(1068, 1160, "CreateJob", anchor="start", **lab)
    s.arrow([(920, b1), (920, 1215), (950, 1215), (950, pb_)])
    s.text(926, 1236, "publish", anchor="start", **lab)
    s.arrow([(1088, mc_y), (1172, mc_y)], "event", (1130, mc_y - 8))
    s.arrow([(1200, b1 + 106), (1200, b1 + 132), (920, b1 + 132), (920, b1 + 108)])
    s.text(1060, b1 + 126, "COMPLETE or ERROR event", **lab)
    s.arrow([(1080, b1), (1080, 1225), (1345, 1225), (1345, b1 - 2)])
    s.text(1212, 1219, "outputs", **lab)
    # streaming presigns private MP4s and thumbnails; delete-cleanup removes a video's objects.
    s.arrow([(st_x, pb_), (st_x, b1 - 2)])
    s.text(st_x + 6, 1190, "presign", anchor="start", **lab)
    s.arrow([(dc_x, pb_), (dc_x, 1195), (1378, 1195), (1378, b1 - 2)])
    s.text(1460, 1189, "delete objects", **lab)
    # The CDN's origin is the videos bucket: down the corridor on the right, in from below.
    s.arrow([(1820, cf_y + 106), (1820, 330), (2270, 330), (2270, b1 + 170), (1360, b1 + 170),
             (1360, b1 + 110)])
    s.text(2278, 760, "origin", anchor="start", **lab)
    s.text(2278, 774, "read", anchor="start", **lab)
    s.text(2278, 788, "(OAC)", anchor="start", **lab)
    # data: the lake and the nightly trending job.
    s.arrow([(ai_x, pb_), (ai_x, b1 - 2)])
    s.text(ai_x + 6, 1190, "PutRecordBatch", anchor="start", **lab)
    s.arrow([(ai_x + 28, fh_y), (1937, fh_y)])
    s.arrow([(tr_x, pb_), (tr_x, 1200), (2130, 1200), (2130, b1 - 2)])
    s.text(2136, 1194, "query", anchor="start", **lab)

    # ---------------- Regional services, row 2: shared ----------------
    b2 = b1 + 200
    s.tile(700, b2, "aws/integration/eventbridge-pipes.png", "EventBridge Pipes",
           "videos stream -> search", "and cleanup FIFO queues")
    s.tile(900, b2, "aws/integration/simple-queue-service-sqs-queue.png", "SQS FIFO",
           "search-index-events,", "delete-cleanup-events")
    s.tile(1100, b2, "aws/security/secrets-manager.png", "Secrets Manager",
           "CDN key, Valkey and", "RabbitMQ passwords")
    s.tile(1290, b2, "aws/management/cloudwatch.png", "CloudWatch",
           "app logs, ~80 alarms,", "canary metrics")
    s.tile(1470, b2, "aws/integration/simple-notification-service-sns-topic.png", "SNS",
           "page and ticket", "email topics")
    s.tile(1640, b2, "aws/compute/ec2-container-registry.png", "ECR", "one repo per", "image")
    s.arrow([(728, b2 + 28), (872, b2 + 28)])

    # ---------------- Notes ----------------
    ny = b2 + 140
    s.note(270, ny, 760, [
        "frontend, canary   -> every backend, never /internal/*",
        "video-catalog, social, upload, streaming",
        "                   -> identity POST /internal/introspect",
        "video-catalog      -> identity GET /users, social GET /stats",
        "recommendations    -> video-catalog GET /videos (?ids=, ?channel_id=),",
        "                      /videos/feed; social GET /stats",
        "Allowed callers live in scripts/lib/mesh_values.py; anything else",
        "gets 403 from the callee's sidecar.",
    ], title="Calls between services (mesh ALLOW lists)")
    s.note(1050, ny, 560, [
        "video.published  <- transcode, video-catalog",
        "video.deleted    <- video-catalog",
        "video.viewed, comment.created <- social",
        "video-catalog consumes published/deleted to drop",
        "its cached feed; analytics-ingest consumes viewed",
        "and deleted for the lake. Best effort: the search",
        "index and cascade delete read the DynamoDB stream.",
    ], title="Events (RabbitMQ, CloudEvents, ids only)")
    s.note(1630, ny, 710, [
        "DynamoDB: Global Tables, last writer wins across Regions",
        "S3 videos: two-way CRR with Replication Time Control;",
        "           raw and the lake stay in their Region",
        "Route 53: latency routing; a failing health check drops",
        "          that Region from the answer",
        "Per Region: cluster, broker, cache, OpenSearch index,",
        "            queues, Pipes and canaries",
    ], title="Active/active across us-west-2 and us-east-2")

    s.write(
        out,
        "Rewind: video streaming on EKS, active/active in us-west-2 and us-east-2",
        "One Region in detail. Viewers sign in at one hostname; the frontend proxies to Rust "
        "services in team namespaces; video bytes come from CloudFront with a signed cookie.",
    )


if __name__ == "__main__":
    architecture(sys.argv[1] if len(sys.argv) > 1 else "architecture.svg")

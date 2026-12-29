# Architecture

Rewind as deployed: one Region in detail (us-west-2; us-east-2 runs the same stack), plus the
pieces both Regions share. See [DESIGN.md](DESIGN.md) for why each piece is the way it is.

![Rewind architecture](diagrams/architecture.png)

## Built from

Every label was checked on 2026-12-29 against this commit and against both live clusters. Code
changed after it may make the diagram wrong.

| Repository | Commit |
|---|---|
| rewind | `0837a7c86ad69c17bada1c300dc89bb112926a21` |

## Reading the diagram

- **Top band, global.** Route 53 answers `<domain>` with the closer Region and drops a Region
  whose `/api/health` check fails. The 12 DynamoDB tables are Global Tables with a replica in each
  Region. CloudFront serves video bytes from the videos bucket, failing over to us-east-2's bucket.
- **Edge.** A viewer reaches the Region through AWS WAF and an ALB that signs them in with the
  identity provider (OIDC) and forwards only to the frontend pods. The frontend's `/api/svc`
  proxy calls every backend by its in-cluster name.
- **Cluster.** Each workload runs in its team's namespace (`service_namespaces` in each env root),
  with an Istio sidecar on every app pod. The note at the bottom left lists which service may
  call which; the mesh refuses everything else.
- **Media and data rows.** An upload goes straight to the raw bucket on presigned URLs, then one
  SQS job; transcode submits it to MediaConvert, whose COMPLETE or ERROR event comes back
  through EventBridge and SQS. analytics-ingest sends view and delete events through Firehose to
  the lake, and the nightly trending job queries it with Athena.
- **Bottom row.** EventBridge Pipes read the `videos` table stream into two FIFO queues: search
  indexes from one, delete-cleanup reclaims a deleted video's rows and objects from the other.

## Redrawing

`diagrams/make.py` draws an SVG with the official icons from the `diagrams` package, and headless
Chrome renders it to the PNG. Run these from the repository root. The Chrome path is the macOS
one; on Linux use `google-chrome` or `chromium`. `--window-size` must match the `Svg(W, H)` canvas
in `make.py`.

```bash
python3 -m venv /tmp/diagram-venv && /tmp/diagram-venv/bin/pip install 'diagrams==0.25.1'
/tmp/diagram-venv/bin/python docs/diagrams/make.py /tmp/architecture.svg
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless=new --no-sandbox \
  --disable-gpu --user-data-dir="$(mktemp -d)" --hide-scrollbars --force-device-scale-factor=2 \
  --window-size=2400,1830 --screenshot="$PWD/docs/diagrams/architecture.png" \
  file:///tmp/architecture.svg
```

If Chrome is still running after the PNG is written, stop it with Ctrl-C. When you redraw, check
every changed label against the code and update the commit table above.

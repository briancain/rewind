import { NextResponse } from "next/server";
import type { NextRequest } from "next/server";
import {
  buildNotFoundLogRecord,
  clientIpFromXff,
  isKnownRoute,
} from "@/lib/observability";

// Next 16 renamed Middleware to Proxy (same functionality, `proxy.ts` at the project root).
//
// Logs one structured line per request that will 404, giving the frontend a server-side 404 signal
// it previously had none of: `instrumentation.ts`'s onRequestError only fires for thrown errors, so
// path-probing scans were invisible to CloudWatch and the `vuln-scan-404` alarm never fired through
// ~8k probes in 14 days.
//
// The check is a route-table lookup rather than an observed status because Proxy runs BEFORE routing.
// The alternative — logging from `app/not-found.tsx` — does not work: it is an RSC boundary fallback
// that Next renders as part of ordinary page renders, so it fires on requests that return 200.
// Logging here also cannot alter the response (we always return `next()`).
export function proxy(request: NextRequest) {
  const { pathname } = request.nextUrl;

  if (!isKnownRoute(pathname)) {
    console.warn(
      JSON.stringify(
        buildNotFoundLogRecord({
          path: pathname,
          clientIp: clientIpFromXff(request.headers.get("x-forwarded-for")),
          userAgent: request.headers.get("user-agent"),
        })
      )
    );
  }

  return NextResponse.next();
}

// Skip Next's own static output; those never 404 through the router and would only add overhead.
export const config = {
  matcher: ["/((?!_next/static|_next/image).*)"],
};

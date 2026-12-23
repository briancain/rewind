const API_BASE = process.env.NEXT_PUBLIC_API_URL || "http://localhost:8080";

/** A non-2xx answer from a service. `status` lets a page tell "not found" from "broken". */
export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
  }
}

async function errorFrom(res: Response): Promise<ApiError> {
  const text = await res.text();
  return new ApiError(res.status, text || res.statusText);
}

export async function api<T>(
  path: string,
  options: RequestInit = {}
): Promise<T> {
  const token =
    typeof window !== "undefined" ? localStorage.getItem("token") : null;

  const headers: Record<string, string> = {
    "content-type": "application/json",
    ...(options.headers as Record<string, string>),
  };
  if (token) headers["authorization"] = `Bearer ${token}`;

  const res = await fetch(`${API_BASE}${path}`, { ...options, headers });
  if (!res.ok) throw await errorFrom(res);
  if (res.status === 204) return undefined as T;
  const text = await res.text();
  if (!text) return undefined as T;
  return JSON.parse(text);
}

// Where the browser sends service calls. Always this app's own origin — `app/api/svc` forwards to
// the service inside the cluster (see lib/upstreams.ts for the addresses).
//
// These used to be six public per-service hostnames baked in as NEXT_PUBLIC_* at build time. That
// cannot work once the platform is served from a single authenticated host: the auth session cookie
// is scoped to one host, so each hostname would demand its own interactive login, and a cross-origin
// `fetch` cannot follow an identity-provider redirect to get one. Same-origin relative paths mean one
// login covers everything, and the services stop being publicly reachable.
//
// Local development uses the identical path — the proxy's upstream defaults point at the ports
// scripts/dev.sh starts — so what runs locally is what runs in the cluster.
const SERVICES: Record<string, string> = {
  identity: "/api/svc/identity",
  catalog: "/api/svc/catalog",
  upload: "/api/svc/upload",
  streaming: "/api/svc/streaming",
  social: "/api/svc/social",
  search: "/api/svc/search",
  recommendations: "/api/svc/recommendations",
};

export function serviceUrl(service: keyof typeof SERVICES, path: string) {
  return `${SERVICES[service]}${path}`;
}

export async function svc<T>(
  service: keyof typeof SERVICES,
  path: string,
  options: RequestInit = {}
): Promise<T> {
  const token =
    typeof window !== "undefined" ? localStorage.getItem("token") : null;

  const headers: Record<string, string> = {
    "content-type": "application/json",
    ...(options.headers as Record<string, string>),
  };
  if (token) headers["authorization"] = `Bearer ${token}`;

  const res = await fetch(serviceUrl(service, path), { ...options, headers });
  if (!res.ok) throw await errorFrom(res);
  if (res.status === 204) return undefined as T;
  const body = await res.text();
  if (!body) return undefined as T;
  return JSON.parse(body);
}

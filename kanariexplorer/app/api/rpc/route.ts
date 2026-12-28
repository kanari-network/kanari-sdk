import { NextRequest } from "next/server";

// Server-side JSON-RPC proxy: the browser calls this same-origin route, so no
// RPC CORS configuration is needed on the node. Only configured endpoints may
// be targeted (no open proxy).
const DEFAULT_RPC_URL =
  process.env.NEXT_PUBLIC_RPC_URL || "http://192.168.1.100:19001";

function allowedTargets(): Set<string> {
  const targets = new Set<string>([DEFAULT_RPC_URL]);
  const configured = process.env.NEXT_PUBLIC_RPC_ENDPOINTS;
  if (configured) {
    for (const item of configured.split(",")) {
      const trimmed = item.trim();
      if (!trimmed) continue;
      const separator = trimmed.indexOf("=");
      const url = separator > 0 ? trimmed.slice(separator + 1).trim() : trimmed;
      if (url) targets.add(url);
    }
  }
  return targets;
}

// The explorer discovers authorities from kanari_getNetworkStatus and derives
// their RPC ports, so any port on the configured host (or loopback) is allowed;
// arbitrary hosts are not (no open proxy / SSRF).
function isAllowedTarget(target: string): boolean {
  if (allowedTargets().has(target)) return true;
  try {
    const parsed = new URL(target);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
    const defaultHost = new URL(DEFAULT_RPC_URL).hostname;
    return (
      parsed.hostname === defaultHost ||
      parsed.hostname === "localhost" ||
      parsed.hostname === "127.0.0.1"
    );
  } catch {
    return false;
  }
}

export async function POST(request: NextRequest): Promise<Response> {
  const target = request.nextUrl.searchParams.get("target") || DEFAULT_RPC_URL;
  if (!isAllowedTarget(target)) {
    return new Response(JSON.stringify({ error: "forbidden RPC target" }), {
      status: 400,
      headers: { "Content-Type": "application/json" },
    });
  }

  const body = await request.text();
  const headers: Record<string, string> = { "Content-Type": "application/json" };
  const authorization = request.headers.get("authorization");
  if (authorization) {
    headers["Authorization"] = authorization;
  }

  try {
    const upstream = await fetch(target, {
      method: "POST",
      headers,
      body,
      cache: "no-store",
    });
    const text = await upstream.text();
    return new Response(text, {
      status: upstream.status,
      headers: {
        "Content-Type":
          upstream.headers.get("content-type") || "application/json",
      },
    });
  } catch (error) {
    return new Response(
      JSON.stringify({ error: `RPC upstream unavailable: ${String(error)}` }),
      { status: 502, headers: { "Content-Type": "application/json" } },
    );
  }
}

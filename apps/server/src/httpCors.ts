import { ORCHESTRATION_PROTOCOL_HEADER } from "@t3tools/contracts";

export const browserApiCorsAllowedMethods = ["GET", "POST", "OPTIONS"] as const;
export const browserApiCorsAllowedHeaders = [
  "authorization",
  "b3",
  "traceparent",
  "content-type",
  "dpop",
  ORCHESTRATION_PROTOCOL_HEADER,
] as const;

export const DESKTOP_RENDERER_ORIGINS = ["t3code://app", "t3code-dev://app"] as const;

export const parseDevAllowedOrigins = (value: string): ReadonlyArray<string> =>
  value
    .split(",")
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0);

export const browserDevOrigins = (
  devOrigin: string,
  allowedOrigins: ReadonlyArray<string>,
): ReadonlyArray<string> => [devOrigin, ...DESKTOP_RENDERER_ORIGINS, ...allowedOrigins];

export const browserDevRedirectOrigin = (url: URL | undefined): string | undefined =>
  url && (url.protocol === "http:" || url.protocol === "https:") && !url.username && !url.password
    ? url.origin
    : undefined;

/** MCP refuses every browser Origin with 403, so the browser CORS layer must not answer for it. */
export const MCP_HTTP_PATH = "/mcp";

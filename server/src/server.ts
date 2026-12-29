import OAuthProvider, { type OAuthHelpers } from "@cloudflare/workers-oauth-provider"
import { createMcpHandler } from "agents/mcp/server"
import { API_PREFIX, handleApi } from "./api"
import { handleAuthorize } from "./auth"
import type { UserProps } from "./env"
import { notesServer } from "./mcp"
import { handleFiles, operations } from "./ops"

export { Assistant } from "./assistant"
export { Space } from "./space"

// /mcp needs an OAuth access token; the provider checks it and passes the
// grant's props (the signed-in user) as ctx.props. /mcp/api/ under it is the
// app's JSON API (src/api.ts). Every other path goes to
// `site`: /authorize (behind Cloudflare Access), signed file URLs, and the
// home page. The provider itself serves /token, /register and the
// .well-known metadata.

const mcp = {
  fetch(request: Request, env: Env, ctx: ExecutionContext) {
    const user = (ctx as ExecutionContext & { props: UserProps }).props
    const url = new URL(request.url)
    const origin = url.origin
    if (url.pathname.startsWith(API_PREFIX)) return handleApi(request, operations(user, origin))
    const handler = createMcpHandler(() => notesServer(operations(user, origin)), { route: "/mcp" })
    return handler(request, env, ctx)
  },
}

const HOME = `<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Notes</title></head>
<body><h1>Notes</h1><p>A remote MCP server for notes in Personal and Team Spaces. Add <code>/mcp</code> on this host as a connector.</p></body></html>`

const site = {
  async fetch(request: Request, env: Env & { OAUTH_PROVIDER: OAuthHelpers }) {
    const url = new URL(request.url)
    if (url.pathname === "/authorize") return handleAuthorize(request, env.OAUTH_PROVIDER)
    if (url.pathname.startsWith("/files/")) return handleFiles(request, url)
    if (url.pathname === "/" && request.method === "GET") {
      return new Response(HOME, { headers: { "content-type": "text/html; charset=utf-8" } })
    }
    return new Response("Not found", { status: 404 })
  },
}

let provider: OAuthProvider<Env> | null = null

export default {
  fetch(request: Request, env: Env, ctx: ExecutionContext) {
    provider ??= new OAuthProvider<Env>({
      apiRoute: "/mcp",
      apiHandler: mcp,
      defaultHandler: site as unknown as ExportedHandler<Env>,
      authorizeEndpoint: "/authorize",
      tokenEndpoint: "/token",
      clientRegistrationEndpoint: "/register",
      accessTokenTTL: 3600,
      // The iPhone app's redirect: education.outlearn.notes:/callback (RFC 8252).
      allowPrivateUseRedirectUris: true,
      resourceMetadata: { resource: `${env.PUBLIC_URL}/mcp`, resource_name: "Notes" },
    })
    return provider.fetch(request, env, ctx)
  },
} satisfies ExportedHandler<Env>

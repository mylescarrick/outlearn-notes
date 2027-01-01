import OAuthProvider, { type OAuthHelpers } from "@cloudflare/workers-oauth-provider"
import { createMcpHandler } from "agents/mcp/server"
import { API_PREFIX, handleApi } from "./api"
import { handleAuthorize, page } from "./auth"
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
    const { props, auth } = ctx as ExecutionContext & {
      props: UserProps & { personal?: boolean }
      auth: { scope: string[] }
    }
    const { personal, ...user } = props
    const url = new URL(request.url)
    const origin = url.origin
    if (url.pathname.startsWith(API_PREFIX)) {
      // Old grants predate the explicit consent screen. A scope alone isn't consent.
      return handleApi(
        request,
        operations(user, origin),
        personal === true && auth.scope.includes("guillam:personal"),
      )
    }
    const handler = createMcpHandler(() => notesServer(operations(user, origin)), { route: "/mcp" })
    return handler(request, env, ctx)
  },
}

const site = {
  async fetch(request: Request, env: Env & { OAUTH_PROVIDER: OAuthHelpers }) {
    const url = new URL(request.url)
    if (url.pathname === "/authorize") return handleAuthorize(request, env.OAUTH_PROVIDER)
    if (url.pathname.startsWith("/files/")) return handleFiles(request, url)
    if (url.pathname === "/" && request.method === "GET") {
      const home = page(
        "Guillam",
        "<h1>Connect your notes</h1><p>Add <code>/mcp</code> on this host as an MCP connector for your Personal and Team Spaces.</p>",
      )
      if (env.RELEASE_REVISION && env.LOADER && env.AI)
        home.headers.set("X-Guillam-Revision", env.RELEASE_REVISION)
      return home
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
      resourceMetadata: { resource: `${env.PUBLIC_URL}/mcp`, resource_name: "Guillam" },
    })
    return provider.fetch(request, env, ctx)
  },
} satisfies ExportedHandler<Env>

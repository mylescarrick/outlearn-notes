import { BadInput, Forbidden, Missing, type Operations } from "./ops"

// The app's HTTP JSON API: read-only for now, and as thin as the MCP tools.
// It lives under /mcp/api/ because OAuth access tokens are bound to the /mcp
// resource, which covers the paths below it; the app signs in exactly as an
// MCP client does.
//
//   GET /mcp/api/me                                  the signed-in user
//   GET /mcp/api/spaces                              Spaces, with the caller's role
//   GET /mcp/api/spaces/<space>/pages                the Space's page list
//   GET /mcp/api/spaces/<space>/pages/<id or path>   one page, parsed into blocks

export const API_PREFIX = "/mcp/api/"

export async function handleApi(request: Request, ops: Operations): Promise<Response> {
  if (request.method !== "GET") return error(405, "Only GET is supported.")
  const parts = new URL(request.url).pathname
    .slice(API_PREFIX.length)
    .split("/")
    .filter(Boolean)
    .map(decodeURIComponent)
  try {
    if (parts.length === 1 && parts[0] === "me") return Response.json(ops.user)
    if (parts[0] !== "spaces") return error(404, "No such endpoint.")
    if (parts.length === 1) return Response.json(await ops.listSpaces())
    if (parts[2] === "pages" && parts.length === 3) {
      return Response.json(await ops.listPages(parts[1]!))
    }
    // A page path's slashes may arrive encoded or not.
    if (parts[2] === "pages" && parts.length > 3) {
      return Response.json(await ops.readPage(parts[1]!, parts.slice(3).join("/")))
    }
    return error(404, "No such endpoint.")
  } catch (e) {
    const message = e instanceof Error ? e.message : String(e)
    if (e instanceof Missing) return error(404, message)
    if (e instanceof Forbidden) return error(403, message)
    if (e instanceof BadInput) return error(400, message)
    // A Space's Durable Object throws its NotFound across RPC, which keeps
    // only the message.
    if (/^No (page|attachment) /.test(message)) return error(404, message)
    console.error(JSON.stringify({ event: "api_error", error: message }))
    return error(500, message)
  }
}

const error = (status: number, message: string) => Response.json({ error: message }, { status })

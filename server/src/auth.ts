import type { OAuthHelpers } from "@cloudflare/workers-oauth-provider"
import { env } from "cloudflare:workers"
import { createRemoteJWKSet, jwtVerify, type JWTVerifyGetKey } from "jose"
import type { AccessConfig, UserProps } from "./env"
import { signIn } from "./ops"

// /authorize: the OAuth sign-in page. Cloudflare Access sits in front of
// this one path and signs the user in (Google or a one-time PIN); this page
// checks Access's token, asks the user to approve the client, and completes
// the OAuth grant with the user as its props.
//
// Locally there is no Access: with DEV_LOGIN_EMAIL set (in .dev.vars), a
// request to localhost signs in as that email (or, for a comma-separated
// list, the one the client's login_hint names).

const jwks = new Map<string, JWTVerifyGetKey>()

// The signed-in email, or null.
async function identify(request: Request): Promise<{ email: string; name: string } | null> {
  const url = new URL(request.url)
  const devEmails = (env as { DEV_LOGIN_EMAIL?: string }).DEV_LOGIN_EMAIL?.toLowerCase().split(",")
  const local = (host: string) => host === "localhost" || host === "127.0.0.1"
  if (devEmails?.[0] && local(new URL(env.PUBLIC_URL).hostname) && local(url.hostname)) {
    // A comma-separated list; login_hint picks one other than the first.
    const hint = url.searchParams.get("login_hint")?.toLowerCase()
    const email = hint && devEmails.includes(hint) ? hint : devEmails[0]
    return { email, name: email.split("@")[0]! }
  }
  const token = request.headers.get("cf-access-jwt-assertion")
  if (!token) return null
  const access = env.ACCESS as AccessConfig
  let getKey = jwks.get(access.teamDomain)
  if (!getKey) {
    getKey = createRemoteJWKSet(new URL(`${access.teamDomain}/cdn-cgi/access/certs`))
    jwks.set(access.teamDomain, getKey)
  }
  try {
    const { payload } = await jwtVerify(token, getKey, {
      algorithms: ["RS256"],
      issuer: access.teamDomain,
      audience: access.audience,
      requiredClaims: ["exp", "email"],
    })
    const email = String(payload.email).toLowerCase()
    if (!access.emails.includes(email)) return null
    const name =
      typeof payload.name === "string" && payload.name ? payload.name : email.split("@")[0]!
    return { email, name }
  } catch {
    return null
  }
}

// `formTarget` is the CSP source for where the consent form's POST redirects:
// browsers apply form-action to that redirect too, so 'self' alone blocks it.
const page = (title: string, body: string, status = 200, formTarget?: string) =>
  new Response(
    `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>${title}</title>
<style>body{font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:15vh auto;padding:0 1rem;color:#222}button{font:inherit;padding:.5rem 1.25rem;border-radius:6px;border:1px solid #888;background:#111;color:#fff;cursor:pointer}button.secondary{background:#fff;color:#111}</style>
</head><body>${body}</body></html>`,
    {
      status,
      headers: {
        "content-type": "text/html; charset=utf-8",
        "content-security-policy": `default-src 'none'; style-src 'unsafe-inline'; form-action 'self'${formTarget ? ` ${formTarget}` : ""}; frame-ancestors 'none'`,
        "cache-control": "no-store",
      },
    },
  )

// A native app's private-use scheme has no origin ("null"), so the scheme
// itself is the CSP source.
const formTargetOf = (redirectUri: string) => {
  const url = new URL(redirectUri)
  return url.origin === "null" ? url.protocol : url.origin
}

const escape = (s: string) =>
  s.replace(
    /[&<>"']/g,
    (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!,
  )

export async function handleAuthorize(request: Request, helpers: OAuthHelpers): Promise<Response> {
  const who = await identify(request)
  if (!who)
    return page("Not signed in", "<p>Sign in through Cloudflare Access to continue.</p>", 403)
  let authRequest
  try {
    authRequest = await helpers.parseAuthRequest(request)
  } catch (error) {
    return page(
      "Invalid request",
      `<p>${escape(String((error as Error).message ?? error))}</p>`,
      400,
    )
  }
  const client = await helpers.lookupClient(authRequest.clientId)
  if (!client) return page("Unknown app", "<p>This app is not registered.</p>", 400)
  const clientName = client.clientName || authRequest.clientId

  if (request.method === "GET") {
    // The form posts back to this same URL, so the POST parses and checks
    // the same OAuth request again rather than trusting form fields.
    return page(
      "Allow access to your notes?",
      `<h1>Allow ${escape(clientName)}?</h1>
<p><strong>${escape(clientName)}</strong> wants to read and change the notes in every Space you can use, as <strong>${escape(who.email)}</strong>.</p>
<p>It will redirect to <code>${escape(authRequest.redirectUri)}</code>.</p>
<form method="post"><button name="decision" value="allow">Allow</button> <button class="secondary" name="decision" value="deny">Deny</button></form>`,
      200,
      // A registered redirect URI, checked by parseAuthRequest.
      formTargetOf(authRequest.redirectUri),
    )
  }
  if (request.method !== "POST") return new Response("Method not allowed", { status: 405 })
  // A cross-site form post can't carry this Origin.
  if (request.headers.get("origin") !== new URL(request.url).origin) {
    return page("Refused", "<p>That request came from another site.</p>", 403)
  }
  const form = await request.formData()
  if (form.get("decision") !== "allow") {
    const to = new URL(authRequest.redirectUri)
    to.searchParams.set("error", "access_denied")
    if (authRequest.state) to.searchParams.set("state", authRequest.state)
    return Response.redirect(to.href, 302)
  }
  const user: UserProps = await signIn(who.email, who.name)
  const { redirectTo } = await helpers.completeAuthorization({
    request: authRequest,
    userId: user.userId,
    metadata: { client: clientName },
    scope: authRequest.scope,
    props: user,
  })
  return Response.redirect(redirectTo, 302)
}

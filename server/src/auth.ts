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
export const page = (title: string, body: string, status = 200, formTarget?: string) =>
  new Response(
    `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>${title}</title>
<style>
:root{--paper:#f4f1ea;--ink:#1c2330;--muted:#6b5a47;--rule:#d2ccbf;--focus:#3586cf;color-scheme:light dark}
@media(prefers-color-scheme:dark){:root{--paper:#1c2330;--ink:#ece8df;--muted:#b8b2a6;--rule:#465167;--focus:#a8c3dc}}
body{font:16px/1.5 system-ui,sans-serif;max-width:30rem;margin:clamp(3rem,14vh,9rem) auto;padding:0 1.5rem;background:var(--paper);color:var(--ink);overflow-wrap:anywhere}
header{display:flex;align-items:center;gap:.6rem;font-size:12px;letter-spacing:.24em;font-weight:500;margin-bottom:2rem}
h1{font-size:1.55rem;line-height:1.25;font-weight:500}strong{font-weight:550}code{font-size:.86em;color:var(--muted)}
form{display:flex;flex-wrap:wrap;gap:.6rem;margin-top:1.6rem}button{font:inherit;font-weight:500;padding:.6rem 1rem;border-radius:8px;border:1px solid var(--ink);background:var(--ink);color:var(--paper);cursor:pointer}
button.secondary{background:none;border-color:var(--rule);color:var(--ink)}button:focus-visible{outline:2px solid var(--focus);outline-offset:3px}
</style></head><body><header><svg aria-hidden="true" width="25" height="25" viewBox="0 0 24 24"><path d="M4 20 10.5 4 13 20z" fill="#3586cf"/><path d="M10.5 4 20 20h-7z" fill="#a8c3dc"/></svg>GUILLAM</header>${body}</body></html>`,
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
  const personal = authRequest.scope.includes("guillam:personal")

  if (request.method === "GET") {
    // The form posts back to this same URL, so the POST parses and checks
    // the same OAuth request again rather than trusting form fields.
    return page(
      "Guillam · Allow access?",
      `<h1>Allow ${escape(clientName)}?</h1>
<p><strong>${escape(clientName)}</strong> wants to read and change the notes in every Space you can use, as <strong>${escape(who.email)}</strong>.</p>
${
  personal
    ? `<p>It can read your private chats, ask for you, edit Memory and manage follow-ups and weekly briefs.</p>
<p>It can also approve recurring page reviews. Chat and reviews send personal content to Cloudflare Workers AI and may cost money. <strong>Reviews continue after sign-out.</strong> Stop them in Guillam.</p>`
    : ""
}
<p>It will redirect to <code>${escape(authRequest.redirectUri)}</code>.</p>
<form method="post"><button name="decision" value="${personal ? "personal" : "allow"}">${personal ? "Allow notes and Guillam" : "Allow"}</button> <button class="secondary" name="decision" value="deny">Deny</button></form>`,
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
  if (form.get("decision") !== (personal ? "personal" : "allow")) {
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
    props: { ...user, personal },
  })
  return Response.redirect(redirectTo, 302)
}

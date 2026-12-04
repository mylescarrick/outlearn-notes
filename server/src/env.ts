// Shapes of the JSON bindings in cloudflare.config.ts.

// The Cloudflare Access application in front of /authorize.
export type AccessConfig = {
  teamDomain: string
  audience: string
  // Who may sign in, lowercased. Access's own policy should say the same.
  emails: Array<string>
}

// When a Space commits an author's pending changes to its Artifacts repo.
export type CommitPolicy = {
  // No edits from that author for this long.
  pauseMs: number
  // The author's oldest pending change is this old.
  maxAgeMs: number
  // The author's pending changes exceed this many bytes of changed block text...
  maxBytes: number
  // ...or touch this many blocks.
  maxBlocks: number
}

// The signed-in user, as the OAuth grant's props carry it to /mcp.
export type UserProps = {
  userId: string
  email: string
  name: string
}

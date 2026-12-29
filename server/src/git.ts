import git from "isomorphic-git"
import http from "isomorphic-git/http/web"
import { MemoryFS } from "./memory-fs"

// A Space's clone of its Artifacts repo, kept in the Durable Object's memory.
// The Durable Object is the only writer, so a warm clone is current: each
// commit pushes without fetching first. A rejected push (someone else pushed,
// such as a person with a write token) drops the clone and its token, and the
// next commit starts from fresh ones.

const DIR = "/repo"
const BRANCH = "main"

export type Author = { name: string; email: string }
export type CommitInfo = {
  oid: string
  message: string
  author: Author
  timestamp: number
}

export class SpaceRepo {
  private fs: MemoryFS | null = null
  private token: { secret: string; expiresAt: number } | null = null

  constructor(private repo: () => Promise<ArtifactsRepo>) {}

  private async auth() {
    if (!this.token || this.token.expiresAt < Date.now() + 60_000) {
      using repo = await this.repo()
      const created = await repo.createToken("write", 3600)
      this.token = {
        secret: created.plaintext.split("?expires=")[0]!,
        expiresAt: Date.now() + 3600_000,
      }
    }
    return { username: "x", password: this.token.secret }
  }

  private async remote() {
    using repo = await this.repo()
    return (await repo.info()).remote
  }

  // The clone, made on first use. An empty repo gets a fresh local repo.
  private async open() {
    if (this.fs) return this.fs
    const fs = new MemoryFS()
    await fs.mkdirp(DIR)
    const url = await this.remote()
    const auth = await this.auth()
    // Protocol v1, because only v1 lists the refs: under v2 a repo with
    // commits would look empty and get a fresh root commit no push accepts.
    const info = await git.getRemoteInfo2({ http, url, onAuth: () => auth, protocolVersion: 1 })
    if ((info.refs ?? []).length === 0) {
      await git.init({ fs, dir: DIR, defaultBranch: BRANCH })
      await git.addRemote({ fs, dir: DIR, remote: "origin", url })
    } else {
      await git.clone({
        fs,
        http,
        dir: DIR,
        url,
        ref: BRANCH,
        singleBranch: true,
        onAuth: () => auth,
      })
    }
    this.fs = fs
    return fs
  }

  // Writes the files (null deletes), commits as the author and pushes.
  // Returns null when nothing changed.
  async commit(files: Map<string, string | null>, author: Author, message: string) {
    for (let attempt = 0; ; attempt++) {
      try {
        return await this.commitOnce(files, author, message)
      } catch (error) {
        this.fs = null
        this.token = null
        if (attempt >= 1) throw error
      }
    }
  }

  private async commitOnce(files: Map<string, string | null>, author: Author, message: string) {
    const fs = await this.open()
    for (const [path, content] of files) {
      const full = `${DIR}/${path}`
      if (content === null) {
        const exists = await fs.promises.stat(full).then(
          () => true,
          () => false,
        )
        if (exists) {
          await fs.promises.unlink(full)
          await git.remove({ fs, dir: DIR, filepath: path })
        }
      } else {
        await fs.mkdirp(full.slice(0, full.lastIndexOf("/")))
        await fs.promises.writeFile(full, content)
        await git.add({ fs, dir: DIR, filepath: path })
      }
    }
    const status = await git.statusMatrix({ fs, dir: DIR })
    const changed = status.some(([, head, , stage]) => head !== stage)
    const hasHead = await git.resolveRef({ fs, dir: DIR, ref: "HEAD" }).then(
      () => true,
      () => false,
    )
    if (!changed && hasHead) return null
    const oid = await git.commit({ fs, dir: DIR, message, author })
    const auth = await this.auth()
    const result = await git.push({
      fs,
      http,
      dir: DIR,
      remote: "origin",
      ref: BRANCH,
      onAuth: () => auth,
    })
    if (!result.ok) throw new Error(`push failed: ${JSON.stringify(result.refs)}`)
    return oid
  }

  // Commits that changed the path, newest first.
  async history(path: string, limit: number): Promise<Array<CommitInfo>> {
    const fs = await this.open()
    const head = await git.resolveRef({ fs, dir: DIR, ref: "HEAD" }).catch(() => null)
    if (!head) return []
    const log = await git
      .log({ fs, dir: DIR, ref: BRANCH, filepath: path, depth: limit })
      .catch((error: { code?: string }) => {
        // isomorphic-git throws when the path is not in HEAD's tree.
        if (error.code === "NotFoundError") return []
        throw error
      })
    return log.map((entry) => ({
      oid: entry.oid,
      message: entry.commit.message.trimEnd(),
      author: { name: entry.commit.author.name, email: entry.commit.author.email },
      timestamp: entry.commit.author.timestamp,
    }))
  }

  // The file at a commit, or null.
  async readAt(oid: string, path: string) {
    const fs = await this.open()
    try {
      const { blob } = await git.readBlob({ fs, dir: DIR, oid, filepath: path })
      return new TextDecoder().decode(blob)
    } catch {
      return null
    }
  }

  // Every file under a prefix in HEAD, for rebuilding the Durable Object's
  // copy from the repo.
  async files(prefix: string) {
    const fs = await this.open()
    const out = new Map<string, string>()
    const head = await git.resolveRef({ fs, dir: DIR, ref: "HEAD" }).catch(() => null)
    if (!head) return out
    const paths = await git.listFiles({ fs, dir: DIR, ref: "HEAD" })
    for (const path of paths.filter((p) => p.startsWith(prefix))) {
      const { blob } = await git.readBlob({ fs, dir: DIR, oid: head, filepath: path })
      out.set(path, new TextDecoder().decode(blob))
    }
    return out
  }
}

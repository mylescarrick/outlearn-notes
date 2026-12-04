// The in-memory filesystem isomorphic-git works on inside a Space's Durable
// Object. Only the calls isomorphic-git makes are implemented.

type Entry =
  | { kind: "file"; data: Uint8Array; mtimeMs: number }
  | { kind: "dir"; children: Set<string>; mtimeMs: number }

const fail = (code: string, path: string) =>
  Object.assign(new Error(`${code}: ${path}`), { code, errno: -1, path })

const norm = (path: string) => {
  const parts: Array<string> = []
  for (const p of path.split("/")) {
    if (p === "" || p === ".") continue
    if (p === "..") parts.pop()
    else parts.push(p)
  }
  return `/${parts.join("/")}`
}
const parent = (path: string) => norm(path.slice(0, path.lastIndexOf("/")) || "/")
const base = (path: string) => path.slice(path.lastIndexOf("/") + 1)

class Stats {
  constructor(private entry: Entry) {}
  get size() {
    return this.entry.kind === "file" ? this.entry.data.byteLength : 0
  }
  get mtimeMs() {
    return this.entry.mtimeMs
  }
  get ctimeMs() {
    return this.entry.mtimeMs
  }
  get mode() {
    return this.entry.kind === "file" ? 0o100644 : 0o040000
  }
  dev = 0
  ino = 0
  uid = 0
  gid = 0
  isFile() {
    return this.entry.kind === "file"
  }
  isDirectory() {
    return this.entry.kind === "dir"
  }
  isSymbolicLink() {
    return false
  }
}

export class MemoryFS {
  private entries = new Map<string, Entry>([
    ["/", { kind: "dir", children: new Set(), mtimeMs: Date.now() }],
  ])

  private dir(path: string) {
    const entry = this.entries.get(path)
    if (!entry) throw fail("ENOENT", path)
    if (entry.kind !== "dir") throw fail("ENOTDIR", path)
    return entry
  }

  promises = {
    readFile: async (path: string, options?: { encoding?: string } | string) => {
      const entry = this.entries.get(norm(path))
      if (!entry) throw fail("ENOENT", path)
      if (entry.kind !== "file") throw fail("EISDIR", path)
      const encoding = typeof options === "string" ? options : options?.encoding
      return encoding === "utf8" ? new TextDecoder().decode(entry.data) : entry.data
    },
    writeFile: async (path: string, data: Uint8Array | string) => {
      const p = norm(path)
      const dir = this.dir(parent(p))
      const bytes = typeof data === "string" ? new TextEncoder().encode(data) : new Uint8Array(data)
      this.entries.set(p, { kind: "file", data: bytes, mtimeMs: Date.now() })
      dir.children.add(base(p))
    },
    unlink: async (path: string) => {
      const p = norm(path)
      const entry = this.entries.get(p)
      if (!entry) throw fail("ENOENT", path)
      if (entry.kind !== "file") throw fail("EISDIR", path)
      this.entries.delete(p)
      this.dir(parent(p)).children.delete(base(p))
    },
    readdir: async (path: string) => [...this.dir(norm(path)).children].sort(),
    mkdir: async (path: string) => {
      const p = norm(path)
      if (this.entries.has(p)) throw fail("EEXIST", path)
      this.dir(parent(p)).children.add(base(p))
      this.entries.set(p, { kind: "dir", children: new Set(), mtimeMs: Date.now() })
    },
    rmdir: async (path: string) => {
      const p = norm(path)
      if (this.dir(p).children.size > 0) throw fail("ENOTEMPTY", path)
      this.entries.delete(p)
      this.dir(parent(p)).children.delete(base(p))
    },
    stat: async (path: string) => {
      const entry = this.entries.get(norm(path))
      if (!entry) throw fail("ENOENT", path)
      return new Stats(entry)
    },
    lstat: async (path: string) => this.promises.stat(path),
    readlink: async (path: string): Promise<string> => {
      throw fail("EINVAL", path)
    },
    symlink: async (_target: string, path: string) => {
      throw fail("EPERM", path)
    },
    chmod: async () => {},
  }

  // mkdir -p
  async mkdirp(path: string) {
    let p = ""
    for (const part of norm(path).split("/").slice(1)) {
      p += `/${part}`
      if (!this.entries.has(p)) await this.promises.mkdir(p)
    }
  }
}

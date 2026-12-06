import { WsClient, RpcError } from './wsclient'

export interface FileEntry {
  name: string
  is_dir: boolean
  size: number
  mtime_ms: number
}

/**
 * Transfers move in pieces of this size, a few in flight at once. A dropped
 * connection costs at most the pieces in flight: the transfer picks up from
 * the last piece that made it.
 */
const PIECE = 256 * 1024
const WINDOW = 4
/** Give up after this many dropped connections in a row, about a second apart. */
const MAX_RETRIES = 30

/** An error retrying won't fix. */
class Fatal extends Error {}

let main: WsClient
let rootKey: CryptoKey

/** File requests go over the app's encrypted WebSocket, see server/src/rpc.rs. */
export function bindApi(ws: WsClient, key: CryptoKey) {
  main = ws
  rootKey = key
}

// Transfers get a connection of their own, so a big download never queues
// in front of terminal output. Opened on demand, closed when idle.
let xfer: WsClient | null = null
let xferUsers = 0
function acquire(): WsClient {
  if (!xfer) {
    xfer = new WsClient(rootKey, true)
    xfer.connect()
  }
  xferUsers++
  return xfer
}
function release() {
  if (--xferUsers === 0 && xfer) {
    xfer.close()
    xfer = null
  }
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

async function jsonFetch(url: string, init?: RequestInit): Promise<any> {
  const res = await fetch(url, init)
  const body = await res.json().catch(() => ({}))
  if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`)
  return body
}

const call = async (req: Record<string, unknown>) => (await main.rpc(req)).json

type Progress = (done: number, total: number) => void

/** Fetch `path` piece by piece, handing each to `write` in order. */
async function download(path: string, write: (b: Uint8Array) => unknown, onProgress: Progress) {
  const ws = acquire()
  try {
    let got = 0
    let size = -1
    let fails = 0
    while (size < 0 || got < size) {
      const q: { off: number; reply: ReturnType<WsClient['rpc']> }[] = []
      let next = got
      try {
        while (size < 0 || got < size) {
          // Until the first reply tells the size, ask for one piece only.
          while (q.length < (size < 0 ? 1 : WINDOW) && (size < 0 || next < size)) {
            const reply = ws.rpc({ op: 'download', path, offset: next, len: PIECE })
            reply.catch(() => {})
            q.push({ off: next, reply })
            next += PIECE
          }
          const { off, reply } = q.shift()!
          const { json, data } = await reply
          if (size >= 0 && json.size !== size) throw new Fatal('the file changed during the download')
          size = json.size
          if (off !== got || data.length !== Math.min(PIECE, size - off))
            throw new Fatal('the file changed during the download')
          await write(data)
          got += data.length
          fails = 0
          onProgress(got, size)
        }
      } catch (e) {
        if (e instanceof RpcError || e instanceof Fatal || ++fails > MAX_RETRIES) throw e
        await sleep(1000)
      }
    }
  } finally {
    release()
  }
}

/**
 * Upload `file` to `path` piece by piece. Dropping the same file into the
 * same folder again resumes where it stopped (server/src/upload.rs).
 */
async function upload(path: string, file: File, onProgress: Progress) {
  const ws = acquire()
  const key = `${file.size}:${file.lastModified}`
  try {
    let fails = 0
    for (;;) {
      try {
        const { json } = await ws.rpc({ op: 'upload_open', path, size: file.size, key })
        let sent: number = json.offset
        onProgress(sent, file.size)
        const q: ReturnType<WsClient['rpc']>[] = []
        let next = sent
        while (sent < file.size) {
          while (q.length < WINDOW && next < file.size) {
            const end = Math.min(next + PIECE, file.size)
            const piece = new Uint8Array(await file.slice(next, end).arrayBuffer())
            const reply = ws.rpc({ op: 'upload_write', path, key, offset: next }, piece)
            reply.catch(() => {})
            q.push(reply)
            next = end
          }
          sent = (await q.shift()!).json.offset
          fails = 0
          onProgress(sent, file.size)
        }
        return
      } catch (e) {
        // Offset mismatch and "locked" say retry; asking for the offset again fixes them.
        if ((e instanceof RpcError && !e.body.retry) || ++fails > MAX_RETRIES) throw e
        await sleep(1000)
      }
    }
  } finally {
    release()
  }
}

export const api = {
  me: () => jsonFetch('/api/me'),
  /** `auth` is the token from crypto.fromPassword, never the password. */
  login: (auth: string) =>
    jsonFetch('/api/login', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ auth }),
    }),
  logout: () => jsonFetch('/api/logout', { method: 'POST' }),
  listDir: (path: string): Promise<{ path: string; entries: FileEntry[] }> => call({ op: 'list', path }),
  readFile: (path: string): Promise<{ content: string; mtime_ms: number }> => call({ op: 'read', path }),
  writeFile: (path: string, content: string, expect_mtime_ms?: number) =>
    call({ op: 'write', path, content, expect_mtime_ms }),
  fsOp: (op: { op: string; path: string; to?: string }) => call(op),
  download,
  upload,
}

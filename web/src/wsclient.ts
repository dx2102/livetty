// WS protocol: frame = [type: u8][id: u32 LE][payload]
// type 0 = raw terminal bytes; type 1 = JSON control/events;
// type 2 = file request / reply, id = request id,
//          payload = [json length: u32 LE][json][binary data]
//
// Each connection starts with a nonce exchange, after which every frame is
// AES-GCM encrypted in both directions (see crypto.ts).

import { NONCE_LEN, counterIv, sessionKeys } from './crypto'

const FT_BYTES = 0
const FT_JSON = 1
const FT_RPC = 2

const te = new TextEncoder()
const td = new TextDecoder()

export interface TermInfo {
  id: number
  title: string
  rows: number
  cols: number
  exited: boolean
}

export type WsEvent =
  | { ev: 'hello'; terminals: TermInfo[]; home: string }
  | { ev: 'create_ok'; term: TermInfo }
  | { ev: 'created'; term: TermInfo }
  | { ev: 'attached'; id: number; sub: number; exited: boolean }
  | { ev: 'removed'; id: number }
  | { ev: 'exited'; id: number }
  | { ev: 'title'; id: number; title: string }
  | { ev: 'resized'; id: number; rows: number; cols: number }
  | { ev: 'error'; msg: string }

type EventHandler = (ev: WsEvent) => void
type BytesHandler = (id: number, data: Uint8Array) => void

/** A file request the server answered with an error status. */
export class RpcError extends Error {
  status: number
  body: any
  constructor(body: any) {
    super(body.error || `error ${body.status}`)
    this.status = body.status
    this.body = body
  }
}

interface Pending {
  resolve: (r: { json: any; data: Uint8Array }) => void
  reject: (e: Error) => void
}

export class WsClient {
  private ws: WebSocket | null = null
  private backoff = 0
  private closed = false
  /** Keys agreed and the server's first message decrypted. */
  private ready = false
  private txKey: CryptoKey | null = null
  private txCount = 0
  private txChain: Promise<unknown> = Promise.resolve()
  private nextReq = 1
  private pending = new Map<number, Pending>()
  private waiters: (() => void)[] = []
  onEvent: EventHandler = () => {}
  onBytes: BytesHandler = () => {}
  /** Fires when the connection is (re)established: app uses it to re-attach all open terminals. */
  onOpen: () => void = () => {}
  onDown: () => void = () => {}
  /** Not even the server's first message decrypts: the stored key is wrong. */
  onKeyError: () => void = () => {}

  /** `quiet`: a connection for file transfers only, the server sends it no events. */
  constructor(
    private key: CryptoKey,
    private quiet = false,
  ) {}

  connect() {
    const proto = location.protocol === 'https:' ? 'wss' : 'ws'
    const ws = new WebSocket(`${proto}://${location.host}/ws${this.quiet ? '?quiet' : ''}`)
    ws.binaryType = 'arraybuffer'
    this.ws = ws
    this.ready = false
    const clientNonce = crypto.getRandomValues(new Uint8Array(NONCE_LEN))
    let keys: ReturnType<typeof sessionKeys> | null = null
    let rxCount = 0
    let rxChain: Promise<unknown> = Promise.resolve()

    ws.onopen = () => ws.send(clientNonce)
    ws.onmessage = (e) => {
      if (!(e.data instanceof ArrayBuffer)) return
      const data = new Uint8Array(e.data as ArrayBuffer)
      if (!keys) {
        // The first message is the server's nonce, in plain text.
        keys = sessionKeys(this.key, clientNonce, data)
        return
      }
      const k = keys
      const iv = counterIv(rxCount++)
      const plain = k.then(({ rx }) => crypto.subtle.decrypt({ name: 'AES-GCM', iv }, rx, data))
      plain.catch(() => {})
      // Decryptions run in parallel, handling stays in arrival order.
      rxChain = rxChain
        .then(() => plain)
        .then(
          async (buf) => {
            if (this.ws !== ws) return
            if (!this.ready) {
              this.txKey = (await k).tx
              this.txCount = 0
              this.txChain = Promise.resolve()
              this.ready = true
              this.backoff = 0
              this.onOpen()
              for (const w of this.waiters.splice(0)) w()
            }
            this.dispatch(new Uint8Array(buf))
          },
          () => {
            if (this.ws !== ws) return
            if (this.ready) {
              // Was fine until now: altered in transit, or a bug. Start over.
              ws.close()
            } else {
              this.closed = true
              ws.close()
              this.onKeyError()
            }
          },
        )
    }
    ws.onclose = () => {
      if (this.ws !== ws) return
      this.ws = null
      this.ready = false
      this.txKey = null
      for (const p of this.pending.values()) p.reject(new Error('connection lost'))
      this.pending.clear()
      if (this.closed) return
      this.onDown()
      setTimeout(() => this.connect(), this.backoff)
      // 0 → 500 on first fail, then exponential doubling up to 5s
      this.backoff = this.backoff === 0 ? 500 : Math.min(this.backoff * 2, 5000)
    }
    ws.onerror = () => ws.close()
  }

  close() {
    this.closed = true
    this.ws?.close()
  }

  get connected() {
    return this.ready && this.ws?.readyState === WebSocket.OPEN
  }

  private dispatch(buf: Uint8Array) {
    if (buf.length < 5) return
    const ft = buf[0]
    const id = new DataView(buf.buffer, buf.byteOffset).getUint32(1, true)
    const payload = buf.subarray(5)
    if (ft === FT_BYTES) {
      this.onBytes(id, payload)
    } else if (ft === FT_JSON) {
      try {
        this.onEvent(JSON.parse(td.decode(payload)))
      } catch {}
    } else if (ft === FT_RPC) {
      const p = this.pending.get(id)
      if (!p) return
      this.pending.delete(id)
      try {
        const n = new DataView(payload.buffer, payload.byteOffset).getUint32(0, true)
        const json = JSON.parse(td.decode(payload.subarray(4, 4 + n)))
        if (json.status === 200) p.resolve({ json, data: payload.subarray(4 + n) })
        else p.reject(new RpcError(json))
      } catch (e: any) {
        p.reject(e)
      }
    }
  }

  /** Encrypt and send. Encryption is async, so a chain keeps the send order. */
  private send(frame: Uint8Array<ArrayBuffer>) {
    const ws = this.ws
    const key = this.txKey
    if (!ws || !this.ready || !key) return
    const sealed = crypto.subtle.encrypt({ name: 'AES-GCM', iv: counterIv(this.txCount++) }, key, frame)
    this.txChain = this.txChain
      .then(() => sealed)
      .then(
        (buf) => ws.readyState === WebSocket.OPEN && ws.send(buf),
        () => {},
      )
  }

  private frame(ft: number, id: number, payload: Uint8Array) {
    const buf = new Uint8Array(5 + payload.length)
    buf[0] = ft
    new DataView(buf.buffer).setUint32(1, id, true)
    buf.set(payload, 5)
    return buf
  }

  sendInput(id: number, data: string | Uint8Array) {
    if (!this.connected) return
    const bytes = typeof data === 'string' ? te.encode(data) : data
    this.send(this.frame(FT_BYTES, id, bytes))
  }

  sendOp(op: Record<string, unknown>) {
    if (!this.connected) return
    this.send(this.frame(FT_JSON, 0, te.encode(JSON.stringify(op))))
  }

  /** Resolves once connected, or rejects after `ms`. */
  private whenReady(ms = 15000): Promise<void> {
    if (this.connected) return Promise.resolve()
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error('not connected')), ms)
      this.waiters.push(() => {
        clearTimeout(t)
        resolve()
      })
    })
  }

  /**
   * A file request (server/src/rpc.rs). Rejects with RpcError on an error
   * status, or a plain Error if the connection drops before the reply.
   */
  async rpc(req: Record<string, unknown>, data?: Uint8Array): Promise<{ json: any; data: Uint8Array }> {
    await this.whenReady()
    const json = te.encode(JSON.stringify(req))
    const payload = new Uint8Array(4 + json.length + (data?.length ?? 0))
    new DataView(payload.buffer).setUint32(0, json.length, true)
    payload.set(json, 4)
    if (data) payload.set(data, 4 + json.length)
    const id = this.nextReq
    this.nextReq = (this.nextReq % 0xffffffff) + 1
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject })
      this.send(this.frame(FT_RPC, id, payload))
    })
  }
}

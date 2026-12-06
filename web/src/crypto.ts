// Browser half of server/src/crypto.rs, see there for the scheme.
//
// The password is turned into a login token and a root key right here. Only
// the token is sent. The root key is kept in IndexedDB as a non-extractable
// CryptoKey: scripts on this page can use it, but nothing can read its bytes.

const te = new TextEncoder()
const SALT = te.encode('livetty v1')
export const NONCE_LEN = 32

function hex(buf: ArrayBuffer): string {
  return [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, '0')).join('')
}

function hkdf(salt: Uint8Array, info: string) {
  return { name: 'HKDF', hash: 'SHA-256', salt, info: te.encode(info) }
}

/** From the typed password: the login token (hex) and the root key. */
export async function fromPassword(password: string): Promise<{ auth: string; key: CryptoKey }> {
  if (!crypto.subtle) throw new Error('Encryption needs HTTPS or localhost')
  const ikm = await crypto.subtle.importKey('raw', te.encode(password), 'HKDF', false, ['deriveBits'])
  const auth = hex(await crypto.subtle.deriveBits(hkdf(SALT, 'auth'), ikm, 256))
  const root = await crypto.subtle.deriveBits(hkdf(SALT, 'enc'), ikm, 256)
  const key = await crypto.subtle.importKey('raw', root, 'HKDF', false, ['deriveKey'])
  return { auth, key }
}

/** AES-GCM keys for one connection: tx = browser to server, rx = back. */
export async function sessionKeys(root: CryptoKey, clientNonce: Uint8Array, serverNonce: Uint8Array) {
  const salt = new Uint8Array(NONCE_LEN * 2)
  salt.set(clientNonce)
  salt.set(serverNonce, NONCE_LEN)
  const derive = (info: string) =>
    crypto.subtle.deriveKey(hkdf(salt, info), root, { name: 'AES-GCM', length: 256 }, false, [
      'encrypt',
      'decrypt',
    ])
  const [tx, rx] = await Promise.all([derive('c2s'), derive('s2c')])
  return { tx, rx }
}

/** 12 byte GCM nonce: 4 zero bytes, then the message counter big-endian. */
export function counterIv(n: number): Uint8Array<ArrayBuffer> {
  const iv = new Uint8Array(12)
  const v = new DataView(iv.buffer)
  v.setUint32(4, Math.floor(n / 2 ** 32))
  v.setUint32(8, n >>> 0)
  return iv
}

// ---------- root key storage (IndexedDB, shared by all tabs) ----------

function store<T>(mode: IDBTransactionMode, op: (s: IDBObjectStore) => IDBRequest): Promise<T> {
  return new Promise((resolve, reject) => {
    const open = indexedDB.open('livetty', 1)
    open.onupgradeneeded = () => open.result.createObjectStore('kv')
    open.onerror = () => reject(open.error)
    open.onsuccess = () => {
      const req = op(open.result.transaction('kv', mode).objectStore('kv'))
      req.onsuccess = () => resolve(req.result as T)
      req.onerror = () => reject(req.error)
    }
  })
}

export const saveKey = (key: CryptoKey) => store<void>('readwrite', (s) => s.put(key, 'root'))
export const loadKey = () =>
  store<CryptoKey | undefined>('readonly', (s) => s.get('root')).catch(() => undefined)
export const clearKey = () => store<void>('readwrite', (s) => s.delete('root')).catch(() => {})

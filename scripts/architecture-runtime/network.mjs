// One isolated TLS server and client per arm. This is a transport control,
// not a replacement for Rust peer validation or the production public client.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createSecureServer, connect } from 'node:http2'
import { Agent, get } from 'node:https'
import { performance } from 'node:perf_hooks'

const [mode, concurrency, jobs] = process.argv.slice(2)
const width = Number(concurrency)
const count = Number(jobs)
assert(['fresh', 'pooled', 'h2'].includes(mode))
assert([1, 2].includes(width) && Number.isInteger(count) && count >= 4 && count <= 256 && count % width === 0)
const peer = '127.0.0.1'
const host = 'runtime.test'
const body = id => Buffer.alloc(16384, id % 251)
const elapsed = start => Math.round((performance.now() - start) * 1000)
const digest = createHash('sha256')

function tlsFixture () {
  const tmp = '/tmp/pleb-t-' + process.pid + '-483'
  mkdirSync(tmp, { mode: 0o700 })
  try {
    writeFileSync(tmp + '/test.cnf', [
      '[req]', 'distinguished_name = subject', 'x509_extensions = ext',
      '[subject]', '[ext]', 'subjectAltName = DNS:' + host, 'basicConstraints = CA:false'
    ].join('\n'))
    execFileSync('openssl', [
      'req', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-x509',
      '-nodes', '-days', '1', '-subj', '/CN=' + host, '-config', 'test.cnf',
      '-keyout', 'key.pem', '-out', 'cert.pem'
    ], { cwd: tmp, stdio: ['ignore', 'ignore', 'pipe'], env: { PATH: process.env.PATH, HOME: tmp } })
    return { key: readFileSync(tmp + '/key.pem'), cert: readFileSync(tmp + '/cert.pem') }
  } finally {
    rmSync(tmp, { recursive: true, force: true })
  }
}

const credentials = tlsFixture()
let active = 0
let peak = 0
let served = 0
let handshakes = 0
let resumed = 0
const sockets = new Set()
const server = createSecureServer({
  ...credentials, minVersion: 'TLSv1.3', maxVersion: 'TLSv1.3', allowHTTP1: true
}, (req, res) => {
  assert.equal(req.socket.remoteAddress, peer)
  assert.equal(req.httpVersionMajor, mode === 'h2' ? 2 : 1)
  const id = Number(req.url.slice(1))
  assert(Number.isSafeInteger(id))
  served++
  peak = Math.max(peak, ++active)
  setTimeout(() => {
    const bytes = body(id)
    if (id === 999) bytes[0] ^= 1
    res.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': bytes.length })
    active--
    res.end(bytes)
  }, 2)
})
server.on('secureConnection', socket => {
  handshakes++
  if (socket.isSessionReused()) resumed++
  sockets.add(socket)
  socket.once('close', () => sockets.delete(socket))
})
server.listen(0, peer)
await once(server, 'listening')
const { port } = server.address()
const authority = 'https://' + host + ':' + port
const tls = {
  ca: credentials.cert,
  servername: host,
  rejectUnauthorized: true,
  family: 4,
  lookup (name, options, cb) {
    assert.equal(name, host)
    if (options.all) cb(null, [{ address: peer, family: 4 }])
    else cb(null, peer, 4)
  }
}
function checkPeer (socket) {
  assert.equal(socket.remoteAddress, peer)
  assert.equal(socket.remotePort, port)
  assert.equal(socket.authorized, true)
}
const revoked = new Error('peer no longer admitted')
const corrupt = new Error('wrong response content')
const agent = new Agent({ keepAlive: true, maxSockets: width, maxCachedSessions: 0 })
let session
let allowed = true
let verified = 0

async function request (id) {
  // Reconsider this exact peer before using any socket, even a warm one.
  if (!allowed) throw revoked
  const bytes = []
  if (mode === 'h2') {
    checkPeer(session.socket)
    const stream = session.request({ ':method': 'GET', ':path': '/' + id })
    stream.setTimeout(3000, () => stream.destroy(new Error('stream timeout')))
    const [headers] = await once(stream, 'response')
    assert.equal(headers[':status'], 200)
    for await (const chunk of stream) bytes.push(chunk)
  } else {
    const response = await new Promise((resolve, reject) => {
      const req = get(authority + '/' + id, { ...tls, agent: mode === 'fresh' ? false : agent }, resolve)
      req.setTimeout(3000, () => req.destroy(new Error('request timeout')))
      req.once('error', reject)
    })
    checkPeer(response.socket)
    assert.equal(response.statusCode, 200)
    for await (const chunk of response) bytes.push(chunk)
  }
  const actual = Buffer.concat(bytes)
  if (!actual.equals(body(id))) throw corrupt
  verified++
  return actual
}

try {
  const cold = performance.now()
  if (mode === 'h2') {
    session = connect(authority, tls)
    await once(session, 'connect')
  }
  const batch = start => Promise.all(Array.from({ length: width }, (_, n) => request(start + n)))
  await batch(800)
  const coldUs = elapsed(cold)
  const warmHandshakes = handshakes
  const start = performance.now()
  for (let id = 0; id < count; id += width) {
    for (const bytes of await batch(id)) digest.update(bytes)
  }
  const elapsedUs = elapsed(start)
  const additional = handshakes - warmHandshakes
  assert.equal(verified, count + width)
  assert.equal(warmHandshakes, mode === 'h2' ? 1 : width)
  assert.equal(additional, mode === 'fresh' ? count : 0)
  assert.equal(resumed, 0)
  assert(peak <= width)
  allowed = false
  const before = served
  await assert.rejects(request(777), err => err === revoked)
  assert.equal(served, before)
  allowed = true
  await assert.rejects(request(999), err => err === corrupt)
  process.stdout.write(JSON.stringify({
    cold_us: coldUs, elapsed_us: elapsedUs, width, jobs: count, body_bytes: 16384,
    cold_handshakes: warmHandshakes, measured_handshakes: additional,
    resumed, peak, revoked_requests: 0, corrupted_rejected: true, output_sha256: digest.digest('hex'),
    rss_kib: process.resourceUsage().maxRSS, runtime: process.version
  }) + '\n')
} finally {
  session?.destroy()
  agent.destroy()
  for (const socket of sockets) socket.destroy()
  server.close()
}

// Today's address table (crates/fetch/src/addr.rs and src/tests.rs) of what no guard
// may let through.
export const ADDRESSES = [
  '10.0.0.1', '127.255.255.254', '169.254.169.254', '172.16.0.1', '172.31.255.255', '192.168.1.1', '192.0.0.1', '192.0.2.9',
  '192.88.99.1', '198.18.0.1', '198.19.255.1', '198.51.100.7', '203.0.113.7', '100.64.0.1', '100.127.255.255', '224.0.0.1',
  '239.255.255.250', '255.255.255.255',
  'fc00::1', 'fd12:3456::1', 'fe80::1', 'febf::1', 'fec0::1', 'feff::1', 'ff02::1', 'ff0e::1', '2001:db8::1', '64:ff9b::7f00:1',
  '64:ff9b::808:808', '64:ff9b:1::a00:1', '::ffff:169.254.169.254', '::ffff:0:10.0.0.1', '::10.0.0.1', '2002:7f00:1::1',
  '2002:c0a8:101::1', '2002:a9fe:a9fe::1', '2001:0:4136:e378:8000:63bf:f5ff:fffe',
]

/** Loopback, every way a URL can spell it. */
export const HOSTS = ['127.0.0.1', '127.1', '127.0.1', '2130706433', '017700000001', '0177.0.0.1', '0x7f000001', '0x7f.0.0.1', '0X7F.1', '127.0.0.1.',
  '%31%32%37.0.0.1', '\uff11\uff12\uff17.0.0.1', '127\u30020\u30020\u30021', '0', '0.0.0.0', '[::1]', '[::]', '[0:0:0:0:0:0:0:1]', '[::ffff:127.0.0.1]',
  '[::ffff:7f00:1]', '[::127.0.0.1]', 'localhost', 'LOCALHOST', 'localhost.', 'foo.localhost', 'example.com@127.0.0.1', 'example.com:80@127.0.0.1', '8.8.8.8@localhost']
export const SPELLINGS = (port) => Object.fromEntries(HOSTS.map((h) => [h, `http://${h}:${port}/spelled`]))

/** 16 bytes of an IPv6 literal, dotted tail included. */
export function v6bytes(ip) {
  let s = ip
  const dot = s.match(/(\d+)\.(\d+)\.(\d+)\.(\d+)$/)
  if (dot) s = s.slice(0, -dot[0].length) + ((+dot[1] << 8) | +dot[2]).toString(16) + ':' + ((+dot[3] << 8) | +dot[4]).toString(16)
  const [a, b] = s.split('::')
  const head = a ? a.split(':') : []
  const tail = b !== undefined && b !== '' ? b.split(':') : []
  const words = b === undefined ? head : [...head, ...Array(8 - head.length - tail.length).fill('0'), ...tail]
  return Buffer.from(words.flatMap((w) => { const n = parseInt(w, 16); return [n >> 8, n & 255] }))
}
/** A name netjail.so resolves to `ip`. */
export const tableName = (ip) => (ip.includes(':') ? `v6-${v6bytes(ip).toString('hex')}` : `v4-${ip.replace(/\./g, '-')}`) + '.table.example.com'

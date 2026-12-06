// Generates the development extension's key pair once, so the unpacked dev
// build keeps one extension id (Chrome derives it from the manifest `key`).
// The private half stays in keys/dev-private.pem (git-ignored); only the
// public half, keys/dev-public.pem, is committed and goes into the manifest.
import { createHash, generateKeyPairSync, createPublicKey } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';

const pub = new URL('../keys/dev-public.pem', import.meta.url);
const priv = new URL('../keys/dev-private.pem', import.meta.url);

if (!existsSync(pub)) {
  const { publicKey, privateKey } = generateKeyPairSync('rsa', { modulusLength: 2048 });
  writeFileSync(priv, privateKey.export({ type: 'pkcs8', format: 'pem' }), { mode: 0o600 });
  writeFileSync(pub, publicKey.export({ type: 'spki', format: 'pem' }));
}

/** The manifest `key`: the public key's DER, base64. */
export function manifestKey() {
  return createPublicKey(readFileSync(pub)).export({ type: 'spki', format: 'der' }).toString('base64');
}

/** Chrome's id for an extension with this key: the first 32 hex digits of
 *  the key's SHA-256, written with the letters a–p. */
export function extensionId() {
  const der = Buffer.from(manifestKey(), 'base64');
  return [...createHash('sha256').update(der).digest('hex').slice(0, 32)]
    .map((c) => String.fromCharCode(97 + parseInt(c, 16)))
    .join('');
}

if (import.meta.url === `file://${process.argv[1]}`) console.log(extensionId());

// A false OpenID provider for sso.mjs. It signs whoever PUT /who names in at once, as well or as badly as it is told to.
// Its key is /run/key.pem, which run.sh made, so that OpenSearch can know it before.
import { createHmac, createPrivateKey, createPublicKey, generateKeyPairSync, randomUUID, sign } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';

const ISSUER = 'http://idp:8080';
const privateKey = createPrivateKey(fs.readFileSync('/run/key.pem'));
const publicKey = createPublicKey(privateKey);
const stranger = generateKeyPairSync('rsa', { modulusLength: 2048 }).privateKey;
const codes = new Map();
let who = {};
let redeemed = {};

const base64 = (value) => Buffer.from(typeof value === 'string' ? value : JSON.stringify(value)).toString('base64url');
/** `alg` HS256 signs with the public key as a password, in the shapes that a library may take it in. */
function token({ claims = {}, alg = 'RS256', foreignKey, secret = 'spki', header = {} }) {
  const now = Math.floor(Date.now() / 1000);
  const all = { iss: ISSUER, aud: 'argus', iat: now, exp: now + 3600, sub: 'u', ...claims };
  // null: the claim is left out.
  for (const name of Object.keys(all)) if (all[name] === null) delete all[name];
  const head = `${base64({ alg, kid: 'k', typ: 'JWT', ...header })}.${base64(all)}`;
  if (alg === 'none') return `${head}.`;
  if (alg.startsWith('HS')) {
    const der = publicKey.export({ format: 'der', type: 'spki' });
    const password = {
      spki: der,
      base64: der.toString('base64'),
      pem: publicKey.export({ format: 'pem', type: 'spki' })
    };
    return `${head}.${createHmac('sha256', password[secret]).update(head).digest('base64url')}`;
  }
  return `${head}.${sign('sha256', Buffer.from(head), foreignKey ? stranger : privateKey).toString('base64url')}`;
}
async function bodyOf(request) {
  let text = '';
  for await (const chunk of request) text += chunk;
  return text;
}

const routes = {
  '/.well-known/openid-configuration': () => ({
    issuer: ISSUER,
    authorization_endpoint: `${ISSUER}/authorize`,
    token_endpoint: `${ISSUER}/token`,
    jwks_uri: `${ISSUER}/jwks`,
    end_session_endpoint: `${ISSUER}/end-session`,
    id_token_signing_alg_values_supported: ['RS256']
  }),
  '/jwks': () => ({ keys: [{ ...publicKey.export({ format: 'jwk' }), kid: 'k', alg: 'RS256', use: 'sig' }] }),
  '/who': async (request) => {
    who = JSON.parse(await bodyOf(request));
    return {};
  },
  // A token without a login, for requests to OpenSearch and the gate.
  '/sign': async (request) => ({ token: token(JSON.parse(await bodyOf(request))) }),
  '/redeemed': () => redeemed,
  '/authorize': (_, query, response) => {
    const code = `code-${randomUUID()}`;
    codes.set(code, { ...Object.fromEntries(query), who });
    const back = new URL(query.get('redirect_uri'));
    back.searchParams.set('code', code);
    back.searchParams.set('state', query.get('state'));
    response.writeHead(302, { location: back.href }).end();
  },
  '/token': async (request, _, response) => {
    const form = new URLSearchParams(await bodyOf(request));
    const asked = codes.get(form.get('code'));
    codes.delete(form.get('code'));
    redeemed = {
      asked: Boolean(asked) && asked.redirect_uri === form.get('redirect_uri'),
      challenge: asked?.code_challenge,
      client: form.get('client_id') === 'argus' && form.get('client_secret') === 'client-secret-in-a-file'
    };
    if (!redeemed.asked || !redeemed.client) return void response.writeHead(400).end('{"error":"invalid_grant"}');
    return {
      access_token: `access-${randomUUID()}`,
      token_type: 'Bearer',
      expires_in: 3600,
      id_token: token(asked.who)
    };
  }
};

http
  .createServer(async (request, response) => {
    const url = new URL(request.url, ISSUER);
    const answer = await routes[url.pathname]?.(request, url.searchParams, response);
    if (response.headersSent) return;
    response.writeHead(answer ? 200 : 404, { 'content-type': 'application/json' }).end(JSON.stringify(answer ?? {}));
  })
  .listen(8080);

// Packs the signatures of the browser (WebAuthn) as those of `ssh-keygen -Y sign`,
// so that the device verifies them with OpenSSH.
// The formats are described in the files PROTOCOL.sshsig and PROTOCOL.u2f of OpenSSH.

const NAMESPACE = "c8y-command";
const KEY_TYPE = "sk-ecdsa-sha2-nistp256@openssh.com";
const HASH = "sha512";

const encoder = new TextEncoder();

const toBase64 = (bytes) => btoa(String.fromCharCode(...bytes));
const fromBase64 = (text) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0));
const toBase64Url = (bytes) => toBase64(bytes).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
const fromBase64Url = (text) => fromBase64(text.replaceAll("-", "+").replaceAll("_", "/"));
const toHex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");

function concat(...parts) {
  const all = parts.map((part) => (typeof part === "string" ? encoder.encode(part) : new Uint8Array(part)));
  const bytes = new Uint8Array(all.reduce((length, part) => length + part.length, 0));
  let offset = 0;
  for (const part of all) {
    bytes.set(part, offset);
    offset += part.length;
  }
  return bytes;
}

const uint32 = (value) => [value >>> 24, (value >>> 16) & 255, (value >>> 8) & 255, value & 255];

/** A string of the SSH protocol, which starts with its length */
function string(value) {
  const bytes = concat(value);
  return concat(uint32(bytes.length), bytes);
}

/**
 * The line of `allowed_signers` which trusts a new key for a role
 *
 * Its comment is the id of the credential, which the browser needs to find the key again.
 * `spki` is the public key as given by the browser, which ends with the 65 bytes of the point.
 */
export function signerLine(role, rpId, credentialId, spki) {
  const point = new Uint8Array(spki).slice(-65);
  const key = concat(string(KEY_TYPE), string("nistp256"), string(point), string(rpId));
  return `${role} namespaces="${NAMESPACE}" ${KEY_TYPE} ${toBase64(key)} ${toBase64Url(new Uint8Array(credentialId))}`;
}

/** Reads what is needed to sign from a line made by `signerLine` */
export function parseSignerLine(line) {
  const words = line.trim().split(/\s+/);
  if (words.length !== 5 || words[2] !== KEY_TYPE) {
    throw new Error("This is not the line of a key created with this page");
  }
  return { publicKey: fromBase64(words[3]), credentialId: fromBase64Url(words[4]) };
}

/** The text to sign for a command, prepared as in `sign-command.sh` */
export function prepare(command) {
  const text = command.replace(/\n+$/, "");
  if (text === "") {
    throw new Error("There is nothing to sign");
  }
  // The device escapes these characters in the approval it proposes, so somebody else has added them.
  // Some are invisible, change the order of the text or look like another letter.
  if (text.startsWith("command-guard approve ") && /[^ -~\n\t]/.test(text)) {
    throw new Error("The approval has characters which can be misleading, and is not the one of the device");
  }
  // The signature is a comment, on a line of its own not to be taken for the end of a here-document
  return text.includes("\n") || text.endsWith("\\") ? `${text}\n` : text;
}

/**
 * Signs a command for a device, and returns the text to send
 *
 * `getAssertion` asks the browser to sign the challenge it is given.
 */
export async function sign({ device, command, validity, publicKey }, getAssertion) {
  const text = prepare(command);
  const expires = Math.floor(Date.now() / 1000) + validity;
  const nonce = toHex(crypto.getRandomValues(new Uint8Array(6)));
  // Must be the same as `statement` in device/src/signature.rs
  const statement = `thin-edge-command-v1\ndevice:${device}\nexpires:${expires}\nnonce:${nonce}\n\n${text}`;
  const digest = await crypto.subtle.digest("SHA-512", encoder.encode(statement));
  const header = [string(NAMESPACE), string(""), string(HASH)];

  const assertion = await getAssertion(concat("SSHSIG", ...header, string(digest)));

  const { origin } = JSON.parse(new TextDecoder().decode(assertion.clientDataJSON));
  // The hash of the domain, the flags (1 byte), a counter (4 bytes), then the extensions if any
  const authenticatorData = new Uint8Array(assertion.authenticatorData);
  const signature = concat(
    string(`webauthn-${KEY_TYPE}`),
    string(ecdsaIntegers(new Uint8Array(assertion.signature))),
    authenticatorData.slice(32, 37),
    string(origin),
    string(assertion.clientDataJSON),
    string(authenticatorData.slice(37)),
  );
  const blob = concat("SSHSIG", uint32(1), string(publicKey), ...header, string(signature));
  return `${text} #sshsig:v1:${expires}.${nonce}.${toBase64(blob)}`;
}

/**
 * The two integers of an ECDSA signature, as strings of the SSH protocol
 *
 * They are encoded in the same way in DER: 0x30, length, 0x02, length, r, 0x02, length, s.
 * All the lengths fit in one byte for P-256.
 */
function ecdsaIntegers(der) {
  const end = 4 + der[3];
  return concat(string(der.slice(4, end)), string(der.slice(end + 2)));
}

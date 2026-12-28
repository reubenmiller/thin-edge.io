import { parseSignerLine, sign, signerLine } from "./sshsig.js";

const STORED_SIGNER = "command-guard-signer";
const ES256 = -7;

const $ = (id) => document.getElementById(id);

function show(message, isError = false) {
  $("message").textContent = message;
  $("message").classList.toggle("error", isError);
}

/** Runs the action of a form, and shows why it failed */
function onSubmit(form, action) {
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    show("");
    try {
      await action();
    } catch (error) {
      // The browser gives the same error when the user cancels, when it times out or without any matching key
      show(error.name === "NotAllowedError" ? "Cancelled, or this key was not found" : error.message, true);
    }
  });
}

async function createKey() {
  const role = $("role").value;
  const credential = await navigator.credentials.create({
    publicKey: {
      rp: { id: location.hostname, name: "Command signing" },
      user: { id: crypto.getRandomValues(new Uint8Array(16)), name: role, displayName: role },
      challenge: crypto.getRandomValues(new Uint8Array(32)),
      // The only algorithm for which OpenSSH verifies the signatures of a browser
      pubKeyCredParams: [{ type: "public-key", alg: ES256 }],
      authenticatorSelection: { residentKey: "preferred", userVerification: "required" },
    },
  });
  $("signer").value = signerLine(role, location.hostname, credential.rawId, credential.response.getPublicKey());
  localStorage.setItem(STORED_SIGNER, $("signer").value);
  show("Key created. Add its line to the devices before you use it.");
}

async function signCommand() {
  $("result").hidden = true;
  if ($("signer").value.trim() === "") {
    $("key").open = true;
    throw new Error("Create a key first, or paste the line of an existing one");
  }
  const { publicKey, credentialId } = parseSignerLine($("signer").value);
  const request = {
    device: $("device").value.trim(),
    command: $("command").value,
    validity: Number($("validity").value),
    publicKey,
  };
  $("signed").value = await sign(request, async (challenge) => {
    const credential = await navigator.credentials.get({
      publicKey: {
        rpId: location.hostname,
        challenge,
        allowCredentials: [{ type: "public-key", id: credentialId }],
        userVerification: "required",
      },
    });
    return credential.response;
  });
  $("result").hidden = false;
}

// Another site could show this page under its own content, to have a command signed unnoticed
if (window.top !== window) {
  document.body.textContent = "Open this page in its own tab.";
} else if (location.hostname === "127.0.0.1") {
  // The address printed by `python3 -m http.server`, whereas a browser only accepts a key for a domain name
  location.hostname = "localhost";
} else {
  $("signer").value = localStorage.getItem(STORED_SIGNER) ?? "";
  $("key").open = $("signer").value === "";
  $("signer").addEventListener("change", () => localStorage.setItem(STORED_SIGNER, $("signer").value));
  onSubmit($("create"), createKey);
  onSubmit($("sign"), signCommand);
  // Do not leave the signature of another command than the one shown
  $("sign").addEventListener("input", () => ($("result").hidden = true));
  $("copy").addEventListener("click", async () => {
    await navigator.clipboard.writeText($("signed").value);
    show("Copied");
  });
}

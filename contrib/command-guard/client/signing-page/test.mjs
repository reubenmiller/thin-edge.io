// Signs commands with the page in Chrome, and checks that the device accepts them.
//
//   (cd ../../device && cargo build) && node test.mjs
//
// The keys are simulated by Chrome, which runs with a profile of its own.
// Set CHROME to the path of Chrome or Chromium if it is not found.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { extname, join } from "node:path";
import { after, before, test } from "node:test";

const HERE = import.meta.dirname;
const GUARD = join(HERE, "../../device/target/debug/command-guard");
const CHROME = [
  process.env.CHROME,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
].find((path) => path && existsSync(path));
const TYPES = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };
const KEYS = { "a passkey of the computer": "internal", "a USB security key": "usb" };

let dir, server, chrome, url, browser;

before(async () => {
  assert(CHROME, "Chrome was not found");
  dir = mkdtempSync(join(tmpdir(), "signing-page-"));
  for (const file of ["model.bin", "thresholds.json"]) copyFileSync(join(HERE, "../../model", file), join(dir, file));
  writeFileSync(join(dir, "roles.json"), '{"cmd-admin": ["*"]}');
  server = createServer((request, response) => {
    if (request.url === "/framed") {
      response.setHeader("content-type", "text/html");
      return response.end('<iframe src="/index.html"></iframe>');
    }
    const file = join(HERE, new URL(request.url, "http://localhost").pathname);
    if (!TYPES[extname(file)] || !existsSync(file)) return response.writeHead(404).end();
    response.setHeader("content-type", TYPES[extname(file)]);
    response.end(readFileSync(file));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  url = `http://localhost:${server.address().port}`;
  chrome = spawn(CHROME, ["--headless=new", "--remote-debugging-port=0", "--no-first-run", `--user-data-dir=${dir}/profile`]);
  const endpoint = await new Promise((resolve, reject) => {
    let output = "";
    chrome.stderr.on("data", (data) => {
      output += data;
      const found = output.match(/DevTools listening on (\S+)/);
      if (found) resolve(found[1]);
    });
    chrome.on("exit", () => reject(new Error(output)));
  });
  browser = await connect(endpoint);
}, { timeout: 30_000 });

after(async () => {
  const exited = new Promise((resolve) => chrome?.on("exit", resolve));
  chrome?.kill();
  if (chrome) await exited;
  server?.close();
  rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
});

for (const [name, transport] of Object.entries(KEYS)) {
  test(`the device accepts a command signed with ${name}`, { timeout: 30_000 }, async () => {
    const page = await openPage(transport);
    trust(await createKey(page));
    for (const command of ["uptime", "echo 'é'\necho \"$HOME\" \\"]) {
      const signed = await sign(page, command);
      assert.equal(check(signed, "dev02"), "The signature is not valid for this command and device");
      assert.equal(check(signed.replace("e", "E")), "The signature is not valid for this command and device");
      assert.equal(check(signed), "accepted");
      assert.equal(check(signed), "The signature has already been used");
    }
  });
}

test("a key can be used in another browser with its line", { timeout: 30_000 }, async () => {
  const page = await openPage("usb");
  const line = await createKey(page);
  trust(line);
  await page.run("localStorage.clear(); location.reload()");
  await page.until('document.getElementById("key")?.open');
  assert.equal(await page.run('document.getElementById("signer").value'), "");
  await page.fill("signer", line);
  assert.equal(check(await sign(page, "uptime")), "accepted");
});

test("an approval with misleading characters is not signed", { timeout: 30_000 }, async () => {
  const page = await openPage("internal");
  await createKey(page);
  await assert.rejects(sign(page, "command-guard approve c8y_Restart '{\"a\":\"\u202e\"}'"), /can be misleading/);
});

test("a key can be created from the address printed by the web server", { timeout: 30_000 }, async () => {
  const page = await openPage("internal", "/index.html", url.replace("localhost", "127.0.0.1"));
  trust(await createKey(page));
  assert.equal(check(await sign(page, "uptime")), "accepted");
});

test("the page cannot be shown inside another one", { timeout: 30_000 }, async () => {
  const page = await openPage("internal", "/framed");
  await page.until('document.querySelector("iframe").contentDocument.body?.textContent.includes("in its own tab")');
});

/** Opens the page with a key which its user confirms at once */
async function openPage(transport, path = "/index.html", base = url) {
  // Each context has its own storage, as another browser
  const { browserContextId } = await browser.send("Target.createBrowserContext");
  const { targetId } = await browser.send("Target.createTarget", { url: "about:blank", browserContextId });
  const { sessionId } = await browser.send("Target.attachToTarget", { targetId, flatten: true });
  const send = (method, params) => browser.send(method, params, sessionId);
  const page = {
    async run(expression) {
      const { result, exceptionDetails } = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true, userGesture: true });
      if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
      return result.value;
    },
    // The timeout of the test ends this if it never happens
    async until(condition) {
      const poll = `new Promise((resolve) => { const check = () => (${condition}) ? resolve() : requestAnimationFrame(check); check(); })`;
      for (;;) {
        try {
          return await page.run(poll);
        } catch (error) {
          // The page was loading
          if (!/navigated|destroyed|Cannot find context|null/.test(error.message)) throw error;
        }
      }
    },
    fill: (id, value) =>
      page.run(`{ const field = document.getElementById("${id}"); field.value = ${JSON.stringify(value)};
        for (const type of ["input", "change"]) field.dispatchEvent(new Event(type, { bubbles: true })); }`),
  };
  await send("WebAuthn.enable");
  await send("WebAuthn.addVirtualAuthenticator", {
    options: { protocol: "ctap2", transport, hasResidentKey: true, hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true },
  });
  await send("Page.navigate", { url: base + path });
  await page.until(`location.hostname === "localhost" && location.pathname === "${path}" && document.readyState === "complete"`);
  return page;
}

async function createKey(page) {
  await page.run('document.querySelector("#create button").click()');
  await page.until('document.getElementById("message").textContent !== ""');
  const message = await page.run('document.getElementById("message").textContent');
  assert.match(message, /^Key created/);
  return page.run('document.getElementById("signer").value');
}

/** Signs a command for the device `dev01`, or fails with the message of the page */
async function sign(page, command) {
  await page.fill("device", "dev01");
  await page.fill("command", command);
  await page.run('document.querySelector("#sign button").click()');
  await page.until('!document.getElementById("result").hidden || document.getElementById("message").classList.contains("error")');
  if (await page.run('document.getElementById("result").hidden')) {
    throw new Error(await page.run('document.getElementById("message").textContent'));
  }
  return page.run('document.getElementById("signed").value');
}

function trust(line) {
  writeFileSync(join(dir, "allowed_signers"), `${line}\n`);
}

/** Returns the reason why the device refuses a command, or `accepted` */
function check(text, device = "dev01") {
  const operation = { version: 1, device, name: "c8y_Command", operation: { c8y_Command: { text } } };
  const { status, stderr } = spawnSync(GUARD, ["--model", dir, "--state", join(dir, "state"), "signature"], {
    input: JSON.stringify(operation),
    encoding: "utf8",
  });
  return status === 0 ? "accepted" : stderr.trim().split("\n").at(-1);
}

/** Connects to Chrome with its DevTools protocol */
async function connect(endpoint) {
  const socket = new WebSocket(endpoint);
  const pending = new Map();
  let last = 0;
  socket.addEventListener("message", ({ data }) => {
    const { id, result, error } = JSON.parse(data);
    const request = pending.get(id);
    pending.delete(id);
    if (error) request?.reject(new Error(error.message));
    else request?.resolve(result);
  });
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve);
    socket.addEventListener("error", reject);
  });
  return {
    send: (method, params = {}, sessionId) =>
      new Promise((resolve, reject) => {
        pending.set(++last, { resolve, reject });
        socket.send(JSON.stringify({ id: last, method, params, sessionId }));
      }),
  };
}

// Checks of the built-in page (assets/app.js) over a tiny made-up DOM and server: run by the
// test `the_built_in_page_does_what_it_shows` when Node is installed, or by hand with
// `node app_test.js`.
"use strict";

const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

// ---- a DOM with just what the page uses -------------------------------------------------------

class Node {}
class Text extends Node {
  constructor(text) { super(); this.text = String(text); }
  get textContent() { return this.text; }
}
class Element extends Node {
  constructor(tag) {
    super();
    Object.assign(this, { tag, attrs: {}, kids: [], on: {}, className: "", value: "", checked: false, disabled: false, files: [], parent: null });
  }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  addEventListener(k, f) { (this.on[k] ||= []).push(f); }
  removeEventListener() {}
  append(...kids) {
    for (const k of kids) {
      const n = k instanceof Node ? k : new Text(k);
      n.parent = this;
      this.kids.push(n);
      // a <select> has the value of its first option until another is chosen
      if (this.tag === "select" && this.kids.length === 1) this.value = n.value;
    }
  }
  replaceChildren(...kids) { this.kids = []; this.append(...kids); }
  remove() { if (this.parent) this.parent.kids = this.parent.kids.filter((k) => k !== this); }
  focus() {}
  get textContent() { return this.kids.map((k) => k.textContent).join(""); }
  set textContent(t) { this.kids = [new Text(t)]; }
  all() { return this.kids.flatMap((k) => (k instanceof Element ? [k, ...k.all()] : [])); }
  is(selector) {
    const [tag, cls] = selector.trim().split(".");
    return (!tag || tag === this.tag) && (!cls || this.className.split(" ").includes(cls));
  }
  find(selector) { return this.all().filter((e) => selector.split(",").some((s) => e.is(s))); }
  querySelector(selector) { return this.find(selector)[0] || null; }
}

// ---- a page with a server behind it -------------------------------------------------------------

function page(torrents, opts) {
  const app = new Element("div");
  const body = new Element("body");
  body.append(app);
  const calls = [];
  const timers = new Map();
  let timer = 0;
  const server = {
    status: {}, down: false,
    prefs: { locale: "en", save_path: "D:\\Downloads", max_active_downloads: 3, max_ratio_enabled: true, max_ratio: 1.25, ...(opts || {}).prefs },
    torrents,
  };
  const answer = (url) => {
    const name = url.replace("api/v2/", "").split("?")[0];
    if (server.status[name] || server.status.all) return [server.status[name] || server.status.all, "Unauthorized"];
    if (name === "app/version") return [200, "v5"];
    if (name === "app/preferences") return [200, server.prefs];
    if (name === "sync/maindata") {
      return [200, { rid: 1, full_update: true, torrents: server.torrents, categories: { films: {}, tv: {} }, tags: ["a", "b", "c"], server_state: {} }];
    }
    if (name === "torrents/properties") return [200, {}];
    return [200, "Ok."];
  };
  const context = vm.createContext({
    Node, FormData, URLSearchParams, console, TypeError,
    navigator: { language: (opts || {}).language || "en-US" },
    document: {
      body, documentElement: {}, getElementById: () => app,
      createElement: (tag) => new Element(tag), createTextNode: (t) => new Text(t),
      addEventListener: () => {}, removeEventListener: () => {},
    },
    setTimeout: (f, ms) => { timers.set(++timer, { f, ms }); return timer; },
    clearTimeout: (id) => timers.delete(id),
    fetch: async (url, o) => {
      if (server.down) throw new context.TypeError("Failed to fetch");
      if (o.method === "POST") calls.push([url.replace("api/v2/", ""), o.body instanceof FormData ? Object.fromEntries(o.body) : Object.fromEntries(o.body || [])]);
      const [status, data] = answer(url);
      const json = typeof data !== "string";
      return {
        status, ok: status < 300, statusText: "",
        headers: { get: () => (json ? "application/json" : "text/plain") },
        text: async () => (json ? JSON.stringify(data) : data),
      };
    },
  });
  vm.runInContext(fs.readFileSync(path.join(__dirname, "assets", "app.js"), "utf8"), context);
  const settle = () => new Promise((done) => { setImmediate(() => setImmediate(() => setImmediate(done))); });
  return {
    app, body, calls, server, settle,
    js: (code) => vm.runInContext(code, context),
    button: (label) => body.find("button").filter((b) => b.textContent === label).at(-1),
    async click(label) { for (const f of this.button(label).on.click) f({}); await settle(); },
    dialog: () => body.querySelector("form.dialog"),
    async submit(form) {
      for (const f of form.on.submit) await f({ preventDefault() {} });
      await settle();
    },
    async tick() {
      const due = [...timers];
      timers.clear();
      for (const [, t] of due) t.f();
      await settle();
    },
  };
}

const torrent = (name, more) => ({ name, state: "stalledUP", progress: 1, size: 1, tags: "", category: "", added_on: 1, ...more });
const three = () => ({ h1: torrent("One", { tags: "a, b" }), h2: torrent("Two", { tags: "a, c", category: "tv" }), h3: torrent("Other", { tags: "a" }) });

const checks = {
  async "nothing happens to a torrent a filter hides"() {
    const p = page(three());
    await p.settle();
    p.js("S.selected = new Set(Object.keys(S.torrents)); S.query = 'two'; render()");
    await p.click("Remove");
    const d = p.dialog();
    assert.match(d.textContent, /Remove this torrent\?/);
    assert.match(d.textContent, /Two/);
    assert.doesNotMatch(d.textContent, /One|Other/);
    // the list may change while the question is there: what it named is what goes
    p.js("S.query = ''; render()");
    await p.submit(d);
    assert.deepEqual(p.calls.at(-1), ["torrents/delete", { hashes: "h2", deleteFiles: "false" }]);
    assert.deepEqual(p.js("[...S.selected].sort().join()"), "h1,h3");
    p.js("S.query = 'one'; render()");
    await p.click("Stop");
    assert.deepEqual(p.calls.at(-1), ["torrents/stop", { hashes: "h1" }]);
    const before = p.calls.length;
    p.js("S.query = 'nobody'; render()");
    for (const b of ["Stop", "Remove", "Category…", "Tags…"]) await p.click(b);
    assert.equal(p.calls.length, before);
    assert.equal(p.dialog(), null);
  },

  async "the question says how many and which"() {
    const many = Object.fromEntries([...Array(22)].map((_, i) => [`h${i}`, torrent(`Torrent ${i}`, { added_on: 100 - i })]));
    const p = page(many);
    await p.settle();
    p.js("S.selected = new Set(Object.keys(S.torrents)); render()");
    await p.click("Remove");
    assert.match(p.dialog().textContent, /Remove 22 torrents\?Torrent 0Torrent 1Torrent 2Torrent 3Torrent 4and 17 more/);
    const ru = page(many, { prefs: { locale: "ru" } });
    await ru.settle();
    ru.js("S.selected = new Set(Object.keys(S.torrents)); render()");
    await ru.click("Убрать");
    assert.match(ru.dialog().textContent, /Убрать 22 торрента\?/);
    for (const [n, word] of [[1, "торрент"], [3, "торрента"], [5, "торрентов"], [11, "торрентов"], [14, "торрентов"], [21, "торрент"], [112, "торрентов"]]) {
      assert.equal(ru.js(`T.ru.removeMany(${n})`), `Убрать ${n} ${word}?`);
    }
  },

  async "tags and category change only what was changed"() {
    const p = page(three());
    await p.settle();
    p.js("S.selected = new Set(Object.keys(S.torrents)); render()");
    await p.click("Tags…");
    let d = p.dialog();
    const box = d.querySelector("input");
    assert.equal(box.value, "a", "what all three have");
    assert.match(d.textContent, /Some of them have other tags/);
    let before = p.calls.length;
    await p.submit(d);
    assert.equal(p.calls.length, before, "OK without a change sends nothing");
    await p.click("Tags…");
    d = p.dialog();
    d.querySelector("input").value = "d, e , d";
    await p.submit(d);
    const all = p.js("chosen().map((x) => x.hash).join('|')");
    assert.deepEqual(p.calls.slice(-2), [["torrents/addTags", { hashes: all, tags: "d,e" }], ["torrents/removeTags", { hashes: all, tags: "a" }]]);

    await p.click("Category…");
    d = p.dialog();
    before = p.calls.length;
    assert.match(d.textContent, /Different: leave as they are/);
    await p.submit(d);
    assert.equal(p.calls.length, before);
    await p.click("Category…");
    d = p.dialog();
    const films = d.find("option").find((o) => o.textContent === "films");
    d.querySelector("select").value = films.value;
    await p.submit(d);
    assert.deepEqual(p.calls.at(-1), ["torrents/setCategory", { hashes: all, category: "films" }]);
    // one torrent: its own category stands there, and "None" can be chosen
    p.js("S.selected = new Set(['h2']); render()");
    await p.click("Category…");
    d = p.dialog();
    const select = d.querySelector("select");
    assert.equal(d.find("option").find((o) => o.value === select.value).textContent, "tv");
    select.value = d.find("option").find((o) => o.textContent === "None").value;
    await p.submit(d);
    assert.deepEqual(p.calls.at(-1), ["torrents/setCategory", { hashes: "h2", category: "" }]);
  },

  async "the folder is sent only when it is another one"() {
    const p = page(three());
    await p.settle();
    for (const [folder, sent] of [["D:\\Downloads", undefined], ["E:\\Films", "E:\\Films"], ["", undefined]]) {
      await p.click("Add");
      const d = p.dialog();
      d.querySelector("textarea").value = "magnet:?xt=urn:btih:aa";
      d.find("input").find((i) => i.value === "D:\\Downloads").value = folder;
      await p.submit(d);
      const [call, data] = p.calls.at(-1);
      assert.equal(call, "torrents/add");
      assert.equal(data.savepath, sent);
    }
  },

  async "settings can be saved with any ratio and without a limit"() {
    const p = page(three());
    await p.settle();
    await p.click("Settings");
    let d = p.dialog();
    const numbers = () => d.find("input").filter((i) => i.attrs.type === "number");
    let [active, ratio] = numbers();
    assert.deepEqual([active.value, active.attrs.min, active.attrs.required], ["3", "1", ""]);
    assert.deepEqual([ratio.value, ratio.attrs.step], ["1.25", "any"]);
    active.value = "5";
    await p.submit(d);
    let json = JSON.parse(p.calls.at(-1)[1].json);
    assert.deepEqual([json.max_active_downloads, json.max_ratio], [5, 1.25]);
    p.server.prefs.max_active_downloads = -1;
    await p.click("Settings");
    d = p.dialog();
    [active] = numbers();
    assert.deepEqual([active.value, active.attrs.required], ["", undefined]);
    await p.submit(d);
    json = JSON.parse(p.calls.at(-1)[1].json);
    assert.equal("max_active_downloads" in json, false);
  },

  async "the page says that nobody answers, and goes on"() {
    const p = page(three());
    await p.settle();
    const status = () => p.app.querySelector("footer.status").textContent;
    assert.match(status(), /DHT nodes/);
    p.server.down = true;
    await p.tick();
    assert.match(status(), /^BoltTorrent doesn't answer/);
    p.server.down = false;
    await p.tick();
    assert.match(status(), /DHT nodes/);
    // refused as another site's (a proxy that is not set up): its own words, not an empty list
    p.server.status.all = 401;
    await p.tick();
    assert.match(status(), /^BoltTorrent refused this page/);
    const q = page(three());
    q.server.status.all = 401;
    await q.settle();
    assert.match(q.app.textContent, /BoltTorrent refused this page/);
    q.server.status = {};
    await q.tick();
    assert.ok(q.app.querySelector("footer.status"), "and it begins once it is let in");
  },

  async "a late answer does not wipe the sign-in form"() {
    const p = page(three());
    await p.settle();
    p.js("S.selected = new Set(['h1']); renderDetails()");
    await p.settle();
    await p.click("Sign out");
    const form = p.app.querySelector("form.login");
    form.find("input")[1].value = "half a passw";
    p.server.status = { "torrents/properties": 403, "sync/maindata": 403 };
    p.js("renderDetails(); tick()");
    await p.settle();
    await p.tick();
    assert.equal(p.app.querySelector("form.login"), form);
    assert.equal(form.find("input")[1].value, "half a passw");
  },
};

(async () => {
  let failed = 0;
  for (const [name, check] of Object.entries(checks)) {
    try {
      await check();
      console.log(`ok: ${name}`);
    } catch (e) {
      failed += 1;
      console.log(`FAILED: ${name}\n${e.stack}`);
    }
  }
  process.exit(failed ? 1 : 0);
})();

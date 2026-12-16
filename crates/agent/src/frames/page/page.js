"use strict";

const $ = (id) => document.getElementById(id);
const picked = new Set();
let shown = null;
let open = null;

async function call(path, body) {
  const init = body ? { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) } : {};
  const res = await fetch(path, init);
  if (!res.ok) throw new Error((await res.json().catch(() => ({}))).error || res.statusText);
  return res.json();
}

function el(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") e.className = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v);
  }
  for (const k of kids) e.append(k);
  return e;
}

const time = (ts) => new Date(ts * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });

async function loadDays() {
  const days = await call("days");
  const nav = $("days");
  nav.replaceChildren(...days.map((d) => el("button", { type: "button", "data-day": d.day, onclick: () => showDay(d.day) }, d.day)));
  if (days.length) showDay(days[0].day);
  else $("empty").hidden = false;
}

async function showDay(day) {
  for (const b of $("days").children) b.setAttribute("aria-current", String(b.dataset.day === day));
  shown = await call("day/" + day);
  picked.clear();
  render();
}

// Frames next to each other of the same app and project, at most a few minutes apart, make a run.
function runs(frames) {
  const out = [];
  for (const f of frames) {
    const last = out[out.length - 1];
    const prev = last && last.frames[last.frames.length - 1];
    if (last && last.app === f.app && last.project === f.project && f.ts - prev.ts <= 300) last.frames.push(f);
    else out.push({ app: f.app, project: f.project, shared: f.shared, frames: [f] });
  }
  return out;
}

function render() {
  const frames = shown ? shown.frames : [];
  $("empty").hidden = frames.length > 0;
  $("projects").replaceChildren(...(shown ? shown.projects : []).map((p) => el("option", { value: p })));
  $("frames").replaceChildren(...runs(frames).map((r) => {
    const head = el("h2", {}, r.app, " ", r.project ? r.project : el("span", { class: "none" }, "No project"), " ",
      el("span", { class: "when" }, time(r.frames[0].ts) + " to " + time(r.frames[r.frames.length - 1].ts)));
    if (r.shared) head.append(el("span", { class: "tag" }, "Shared"));
    return el("section", { class: "run" }, head, el("div", { class: "strip" }, ...r.frames.map(card)));
  }));
  tools();
}

function card(f) {
  const look = f.picture
    ? el("img", { src: `pic/${shown.day}/${f.picture}.jpg`, loading: "lazy", alt: "" })
    : el("div", { class: "still" }, "No change");
  const c = el("div", { class: "frame" + (picked.has(f.picture) ? " picked" : "") }, look,
    el("div", { class: "meta" }, el("span", {}, time(f.ts)), el("span", {}, f.change == null ? "" : Math.round(f.change * 100) + "%")));
  if (f.picture) {
    const box = el("input", { type: "checkbox", "aria-label": "Pick" });
    box.checked = picked.has(f.picture);
    box.addEventListener("click", (e) => {
      e.stopPropagation();
      if (box.checked) picked.add(f.picture);
      else picked.delete(f.picture);
      c.classList.toggle("picked", box.checked);
      tools();
    });
    c.prepend(box);
    look.addEventListener("click", () => view(f));
  }
  return c;
}

function tools() {
  $("tools").hidden = picked.size === 0;
  $("picked").textContent = picked.size === 1 ? "1 frame" : picked.size + " frames";
}

function view(f) {
  open = f;
  const img = $("big");
  img.onload = () => heat();
  img.src = `pic/${shown.day}/${f.picture}.jpg`;
  const p = f.pointer;
  const facts = [time(f.ts), f.app, f.project || "No project"];
  if (f.front != null) facts.push("covers " + Math.round(f.front) + "s");
  if (f.change != null) facts.push(Math.round(f.change * 100) + "% changed");
  if (p && p.clicks != null) facts.push(p.clicks + " clicks");
  $("facts").textContent = facts.join(" · ");
  $("viewer").showModal();
}

function heat() {
  const img = $("big"), canvas = $("heat");
  canvas.width = img.clientWidth;
  canvas.height = img.clientHeight;
  const g = canvas.getContext("2d");
  g.clearRect(0, 0, canvas.width, canvas.height);
  const p = open && open.pointer;
  if (!$("showheat").checked || !p || !p.grid.length) return;
  const most = Math.max(...p.grid.map((c) => c[1]));
  const w = canvas.width / 16, h = canvas.height / 9;
  for (const [cell, n] of p.grid) {
    g.fillStyle = `rgba(58, 51, 163, ${0.15 + 0.6 * (n / most)})`;
    g.fillRect((cell % 16) * w, Math.floor(cell / 16) * h, w, h);
  }
}

$("showheat").addEventListener("change", heat);
$("close").addEventListener("click", () => $("viewer").close());
$("delete").addEventListener("click", async () => {
  if (!open || !confirm("Delete this picture? The time it covers goes too.")) return;
  try {
    await call("delete", { day: shown.day, picture: open.picture });
    $("viewer").close();
    await showDay(shown.day);
  } catch (e) {
    alert("Couldn't delete it: " + e.message);
  }
});
$("clear").addEventListener("click", () => { picked.clear(); render(); });
$("put").addEventListener("click", async () => {
  const project = $("project").value.trim();
  if (!project) return $("project").focus();
  try {
    await call("project", { day: shown.day, pictures: [...picked], project });
    $("project").value = "";
    await showDay(shown.day);
  } catch (e) {
    alert("Couldn't put them in " + project + ": " + e.message);
  }
});

loadDays().catch((e) => { $("empty").hidden = false; $("empty").textContent = "Couldn't load your frames: " + e.message; });

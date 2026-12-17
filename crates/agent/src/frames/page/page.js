"use strict";

const $ = (id) => document.getElementById(id);
const picked = new Set();
let shown = null;
let open = -1;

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

const clock = (ts, seconds) => new Date(ts * 1000).toLocaleTimeString([], { hour: "numeric", minute: "2-digit", ...(seconds ? { second: "2-digit" } : {}) });
const plural = (n, one, many) => n + " " + (n === 1 ? one : many);
const local = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;

function dayName(day) {
  const today = new Date();
  const yesterday = new Date(today.getFullYear(), today.getMonth(), today.getDate() - 1);
  if (day === local(today)) return "Today";
  if (day === local(yesterday)) return "Yesterday";
  const [y, m, d] = day.split("-").map(Number);
  return new Date(y, m - 1, d).toLocaleDateString([], { weekday: "short", month: "short", day: "numeric" });
}

async function loadDays() {
  const days = await call("days");
  $("days").replaceChildren(...days.map((d) => el("button", { type: "button", class: "px", "data-day": d.day, onclick: () => showDay(d.day) }, dayName(d.day), el("span", {}, String(d.pictures)))));
  if (days.length) await showDay(days[0].day);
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

const withPicture = () => (shown ? shown.frames.filter((f) => f.picture) : []);

function render() {
  const frames = shown ? shown.frames : [];
  const pics = withPicture();
  $("empty").hidden = frames.length > 0;
  $("stats").hidden = frames.length === 0;
  $("n-pics").textContent = pics.length;
  $("n-apps").textContent = new Set(frames.map((f) => f.app)).size;
  $("n-shared").textContent = pics.filter((f) => f.shared).length;
  $("projects").replaceChildren(...(shown ? shown.projects : []).map((p) => el("option", { value: p })));
  $("frames").replaceChildren(...runs(frames).map((r) => {
    const first = r.frames[0].ts, last = r.frames[r.frames.length - 1].ts;
    const n = r.frames.filter((f) => f.picture).length;
    const head = el("div", { class: "runhead" }, el("h2", {}, r.app),
      r.project ? el("span", { class: "chip px" }, r.project) : el("span", { class: "chip none px" }, "No project"));
    if (r.shared) head.append(el("span", { class: "chip shared px" }, "Shared"));
    head.append(el("span", { class: "when" }, (first === last ? clock(first) : clock(first) + " to " + clock(last)) + " · " + plural(n, "picture", "pictures")));
    return el("section", { class: "run card px" }, head, el("div", { class: "strip" }, ...r.frames.map(card)));
  }));
  tools();
}

function card(f) {
  const look = f.picture
    ? el("button", { type: "button", class: "open", "aria-label": "Open the picture from " + clock(f.ts, true), onclick: () => view(f) },
      el("img", { src: `pic/${shown.day}/${f.picture}.jpg`, loading: "lazy", alt: "" }))
    : el("div", { class: "still" }, "Nothing changed");
  const c = el("div", { class: "frame px" + (picked.has(f.picture) ? " picked" : "") }, look, el("div", { class: "meta" }, el("span", {}, clock(f.ts, true))));
  if (f.picture) {
    const box = el("input", { type: "checkbox", "aria-label": "Pick the picture from " + clock(f.ts, true) });
    box.checked = picked.has(f.picture);
    box.addEventListener("change", () => {
      if (box.checked) picked.add(f.picture);
      else picked.delete(f.picture);
      c.classList.toggle("picked", box.checked);
      tools();
    });
    c.prepend(el("label", { class: "pick" }, box, el("span", { "aria-hidden": "true" })));
  }
  return c;
}

function tools() {
  $("tools").hidden = picked.size === 0;
  $("frames").classList.toggle("picking", picked.size > 0);
  $("picked").textContent = plural(picked.size, "picture", "pictures") + " picked";
}

function view(f) {
  open = withPicture().indexOf(f);
  draw();
  if (!$("viewer").open) $("viewer").showModal();
}

function draw() {
  const list = withPicture();
  const f = list[open];
  const img = $("big");
  img.src = `pic/${shown.day}/${f.picture}.jpg`;
  $("vwhen").textContent = `${dayName(shown.day)}, ${clock(f.ts, true)} · ${f.app}`;
  const facts = [["Project", f.project || "none"]];
  if (f.front != null) facts.push(["In front", Math.round(f.front) + " s"]);
  if (f.change != null) facts.push(["Changed", Math.round(f.change * 100) + "%"]);
  if (f.shared) facts.push(["Shared", "yes"]);
  $("facts").replaceChildren(...facts.map(([k, v]) => el("li", {}, k + " ", el("b", {}, v))));
  $("prev").disabled = open === 0;
  $("next").disabled = open === list.length - 1;
}

function step(by) {
  const list = withPicture();
  if (open + by >= 0 && open + by < list.length) {
    open += by;
    draw();
  }
}

$("prev").addEventListener("click", () => step(-1));
$("next").addEventListener("click", () => step(1));
$("viewer").addEventListener("keydown", (e) => {
  if (e.key === "ArrowLeft") step(-1);
  if (e.key === "ArrowRight") step(1);
});
$("close").addEventListener("click", () => $("viewer").close());
$("delete").addEventListener("click", async () => {
  const f = withPicture()[open];
  if (!f || !confirm("Delete this picture?")) return;
  try {
    await call("delete", { day: shown.day, picture: f.picture });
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

loadDays().catch((e) => {
  $("empty").hidden = false;
  $("empty-text").textContent = "Couldn't load your frames: " + e.message;
});

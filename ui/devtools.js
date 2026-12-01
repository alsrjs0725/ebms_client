// 개발자 도구 창. 가상 드라이브에서 열린 파일을 최근 것부터, 읽기 판정 색과 함께 보여준다.
// 경로·프로세스 이름은 textContent로만 넣는다.
"use strict";

const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);

const POLL_MS = 1000;
const PER_PAGE = 200;

/** 보고 있는 쪽(0부터) */
let page = 0;

function bytes(n) {
  const units = ["B", "KB", "MB", "GB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return i === 0 ? `${n} B` : `${v.toFixed(1)} ${units[i]}`;
}

function timeText(ms) {
  const d = new Date(ms);
  const p = (n, w = 2) => String(n).padStart(w, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}.${p(d.getMilliseconds(), 3)}`;
}

function processName(path) {
  if (!path) return "?";
  return path.split(/[\\/]/).pop();
}

function row(e) {
  const tr = document.createElement("tr");
  if (e.status) tr.className = `access-${e.status}`;
  const cells = [
    timeText(e.at_ms),
    `${processName(e.process)} (${e.pid})`,
    e.path,
    bytes(e.size),
    e.note ?? "",
  ];
  for (const text of cells) {
    const td = document.createElement("td");
    td.textContent = text;
    tr.append(td);
  }
  tr.children[1].title = e.process ?? "";
  tr.children[2].title = e.path;
  tr.children[4].title = e.note ?? "";
  return tr;
}

async function load() {
  const res = await invoke("devtools_page", {
    page,
    perPage: PER_PAGE,
    query: $("filter").value.trim(),
    status: $("status").value,
  });
  const pages = Math.max(1, Math.ceil(res.total / PER_PAGE));
  if (page >= pages && page > 0) {
    page = pages - 1;
    return load();
  }
  $("rows").replaceChildren(...res.entries.map(row));
  $("count").textContent = `${page + 1} / ${pages}쪽 (${res.total.toLocaleString()}개)`;
  $("prev").disabled = page === 0;
  $("next").disabled = page + 1 >= pages;
}

function reload() {
  load().catch(() => {});
}

let filterTimer;
$("filter").addEventListener("input", () => {
  clearTimeout(filterTimer);
  filterTimer = setTimeout(() => {
    page = 0;
    reload();
  }, 250);
});
$("status").addEventListener("change", () => {
  page = 0;
  reload();
});
$("prev").addEventListener("click", () => {
  page = Math.max(0, page - 1);
  reload();
});
$("next").addEventListener("click", () => {
  page += 1;
  reload();
});
$("clear").addEventListener("click", async () => {
  await invoke("devtools_clear");
  page = 0;
  reload();
});

reload();
// 앞쪽을 보고 있을 때만 따라간다(뒤쪽을 넘겨 보는 동안 줄이 밀리지 않게).
setInterval(() => {
  if (!$("pause").checked && page === 0) reload();
}, POLL_MS);

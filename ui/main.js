// 메인 창. 상단 상태 줄과 탭 4개(홈·난이도표·개인 채보·설정).
// 서버가 보낸 문자열은 모두 textContent로만 넣는다.
"use strict";

const invoke = window.__TAURI__.core.invoke;
const $ = (id) => document.getElementById(id);

const OAUTH_NAMES = { google: "Google", discord: "Discord" };
const LOGIN_LABELS = {
  logged_in: "로그인됨",
  needs_login: "다시 로그인 필요",
  logged_out: "로그아웃 상태",
};
const REFRESH_MS = 30_000;
const INSECURE_TEXT = "암호화되지 않은 http 주소입니다. 세션키가 평문으로 전송됩니다.";

/** 브라우저에서 로그인하는 중 */
let loggingIn = false;
/** 미리 받기 범위를 저장하는 중 */
let preSaving = false;
/** 개인 채보 탭이 열려 있음 */
let personalOpen = false;
/** 난이도표 탭이 열려 있으면 곡 받기 진행 상태를 다시 읽는 타이머 */
let tableTimer = null;
const SEARCH_DELAY_MS = 60;
/** 미리 받기 범위에서 쓰는 받을 용량(`pending_download`). 계산 중이면 "loading", 세지 못했으면 null */
let prePending = null;
/** 서버 카드에 보여 줄 받을 용량 { key, at, value } */
let pendingCache = null;
const PENDING_TTL_MS = 5 * 60_000;

function showMessage(text, kind = "error") {
  const el = $("message");
  el.textContent = text;
  el.className = `message ${kind === "info" ? "info" : ""}`;
  el.hidden = !text;
}

function bytes(n) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return i === 0 ? `${n} B` : `${v.toFixed(1)} ${units[i]}`;
}

/** PC 시간대 기준 "2026-10-15 13:34". 웹뷰 로캘 설정에 따라 UTC로 보이지 않게 직접 만든다. */
function timeText(unix) {
  const d = new Date(unix * 1000);
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

function addRow(dl, label, value) {
  const dt = document.createElement("dt");
  dt.textContent = label;
  const dd = document.createElement("dd");
  dd.textContent = value;
  dl.append(dt, dd);
}

/** 한 번 더 눌러야 실행한다 (웹뷰마다 confirm 지원이 달라 직접 만든다). */
function confirmClick(button, label, action) {
  if (!button.dataset.label) button.dataset.label = button.textContent;
  let timer;
  const disarm = () => {
    delete button.dataset.armed;
    button.textContent = button.dataset.label;
  };
  button.addEventListener("click", () => {
    if (!button.dataset.armed) {
      button.dataset.armed = "1";
      button.textContent = label;
      timer = setTimeout(disarm, 4000);
      return;
    }
    clearTimeout(timer);
    disarm();
    action();
  });
}

/** 버튼을 누르는 동안 막고, 오류는 메시지로 보여준다. */
async function run(button, action) {
  if (button) button.disabled = true;
  try {
    await action();
  } catch (e) {
    showMessage(String(e));
  } finally {
    if (button) button.disabled = false;
  }
}

function durationText(secs) {
  if (secs < 60) return `${secs}초`;
  const m = Math.ceil(secs / 60);
  if (m < 60) return `${m}분`;
  return `${Math.floor(m / 60)}시간 ${m % 60}분`;
}

function setChip(el, text, kind) {
  el.textContent = text;
  el.className = `chip ${kind || ""}`;
  el.hidden = !text;
}

/** 지금 서버 정보(`server_info`). 서버가 없으면 null */
let current = null;
let currentDrive = null;
const loggedIn = () => current?.login === "logged_in";
/** DB 불러오기 모드: 로그인 없이 동기화·난이도표를 쓴다. */
const dbMode = () => !!current?.db_path;
/** 동기화·난이도표를 쓸 수 있음(로그인했거나 DB 모드). */
const ready = () => loggedIn() || dbMode();

/** 상단 상태 줄. 어느 탭에서나 보인다. */
function renderStatus() {
  const s = current;
  const d = currentDrive;
  if (!s) setChip($("st-login"), "서버 없음", "warn");
  else if (loggingIn) setChip($("st-login"), "브라우저에서 로그인 중…", "");
  else setChip($("st-login"), `${s.name} · ${LOGIN_LABELS[s.login]}`, s.login === "logged_in" ? "ok" : "warn");

  if (!d) setChip($("st-drive"), "");
  else if (!d.supported) setChip($("st-drive"), "드라이브 미지원", "");
  else if (d.mounted) setChip($("st-drive"), `${d.mount_point} 연결됨`, "ok");
  else setChip($("st-drive"), "드라이브 연결 안 됨", "warn");

  const sy = s?.sync;
  if (!sy) setChip($("st-sync"), "");
  else if (sy.running) setChip($("st-sync"), "동기화 중…", "");
  else if (sy.last_error) setChip($("st-sync"), "동기화 실패", "warn");
  else if (sy.last_ok_at) setChip($("st-sync"), "동기화 완료", "ok");
  else setChip($("st-sync"), "");

  const lt = s?.local_tickets;
  const t = s?.me?.tickets || (lt && { ...lt, next_refill_at: lt.next_refill_in != null ? Math.floor(Date.now() / 1000) + lt.next_refill_in : null });
  if (t) {
    let text = `티켓 ${t.available}/${t.max}`;
    if (t.next_refill_at && t.available < t.max) {
      const secs = Math.max(0, t.next_refill_at - Math.floor(Date.now() / 1000));
      text += ` · 다음 ${durationText(secs)} 후`;
    }
    setChip($("st-tickets"), text, t.available > 0 ? "" : "warn");
  } else setChip($("st-tickets"), "");

  $("st-sync-now").hidden = !ready();
}

/** 홈 탭: 처음 설정 순서와 서버 카드 */
function renderHome() {
  const s = current;
  const d = currentDrive;
  const done = {
    server: !!s,
    login: ready(),
    drive: !!d?.mounted,
  };
  const setup = $("setup");
  for (const li of setup.children) {
    li.classList.toggle("done", !!done[li.dataset.step]);
  }
  setup.hidden = done.server && done.login && done.drive;
  if (s && d?.mount_point) $("setup-folder").textContent = `${d.mount_point}\\${s.name}`;

  $("no-server").hidden = !!s;
  $("server").hidden = !s;
  if (!s) return;

  $("sv-name").textContent = s.name;
  $("sv-url").textContent = s.url;
  $("sv-insecure").hidden = !s.insecure;
  const badge = $("sv-badge");
  badge.textContent = loggingIn ? "브라우저에서 로그인 중…" : LOGIN_LABELS[s.login];
  badge.className = `badge ${s.login}`;

  const dl = $("sv-account");
  dl.replaceChildren();
  if (s.me) {
    const me = s.me;
    addRow(dl, "계정", me.display_name);
    const oauths = me.oauths.map((o) => OAUTH_NAMES[o.oauth] || o.oauth);
    addRow(dl, "로그인 수단", oauths.length ? `${oauths.join(", ")}로 로그인 가능` : "-");
    const t = me.tickets;
    let tickets = `${t.available} / ${t.max}`;
    if (t.next_refill_at && t.available < t.max) {
      const secs = Math.max(0, t.next_refill_at - Math.floor(Date.now() / 1000));
      tickets += ` (다음 티켓 ${durationText(secs)} 후)`;
    }
    addRow(dl, "플레이 티켓", tickets);
    const p = me.pre;
    let pre = `${bytes(p.used_bytes)} / ${bytes(p.limit_bytes)}`;
    if (p.throttled) pre += ` (한도 초과, ${p.throttled_kbps} Kbps로 감속 중)`;
    addRow(dl, `사전 다운로드 (${p.month})`, pre);
  } else if (s.error) {
    addRow(dl, "상태", `서버에 연결하지 못했습니다: ${s.error}`);
  }
  dl.hidden = !dl.children.length;
  $("sv-session-file").hidden = !s.session_in_file;

  const sync = $("sv-sync");
  const last = s.sync.last_ok_at ? `마지막 동기화 ${timeText(s.sync.last_ok_at)}` : "";
  sync.textContent = s.sync.last_error && !s.sync.running
    ? (last ? `${s.sync.last_error} · ${last}` : s.sync.last_error)
    : last;
  sync.hidden = !sync.textContent;

  const scope = $("sv-pre-scope");
  scope.textContent = s.pre_tables
    ? `미리 받기: 난이도표 ${s.pre_tables.length}개의 곡`
    : "미리 받기: 전곡";
  scope.hidden = !ready();
  if (!scope.hidden) {
    const base = scope.textContent;
    cardPending(s)
      .then((p) => {
        if (p) scope.textContent = `${base} · 다음 동기화에 받을 용량 ${pendingText(p, s.pre_tables)}`;
      })
      .catch(() => {});
  }

  $("login").hidden = loggedIn();
  $("login").disabled = loggingIn;

  // 받을 곳: 서버 / DB 파일
  const src = $("sv-source");
  if (dbMode()) {
    const db = s.db;
    src.textContent = db
      ? `받을 곳: DB 파일 (${db.path}, ${timeText(db.created_at)}에 만든 DB, ${bytes(db.bytes)}) · 곡은 pixeldrain 먼저, 로그인돼 있으면 서버에서도`
      : `받을 곳: DB 파일 (${s.db_path}) · 아직 불러오지 않음`;
  } else {
    src.textContent = "받을 곳: 서버";
  }
  if (dbMode() && s.local_tickets) {
    const t = s.local_tickets;
    addRow(dl, "로컬 티켓 (DB 모드)", `${t.available} / ${t.max}${t.next_refill_in != null && t.available < t.max ? ` (다음 티켓 ${durationText(t.next_refill_in)} 후)` : ""}`);
    dl.hidden = false;
  }
  $("db-reload").hidden = !dbMode();
  $("use-server").hidden = !dbMode();
  $("use-db").textContent = dbMode() ? "다른 DB 폴더 고르기" : "DB 파일로 바꾸기";
}

/** 설정 탭 중 서버에 딸린 부분: 캐시 사용량, 계정·서버 관리 */
function renderServerSettings() {
  const s = current;
  const u = s?.usage;
  const usage = $("usage");
  usage.textContent = u
    ? `지금 캐시 ${bytes(u.cache_bytes)} / ${bytes(u.cache_limit)} · 로컬 데이터 전체 ${bytes(u.total_bytes)}`
    : "";
  usage.hidden = !u;
  $("clear-cache").disabled = !u || u.cache_bytes === 0;

  $("manage").hidden = !s;
  if (!s) return;
  $("logout").hidden = s.login === "logged_out";
  $("account-link").hidden = !loggedIn();
  setLabel($("remove-purge"), u ? `서버 삭제 + 로컬 데이터 지우기 (${bytes(u.total_bytes)})` : "서버 삭제 + 로컬 데이터 지우기");
}

/** confirmClick이 "한 번 더" 상태일 때는 글자를 바꾸지 않는다. */
function setLabel(button, text) {
  button.dataset.label = text;
  if (!button.dataset.armed) button.textContent = text;
}

/** 로그인·서버 유무에 따라 탭 안 내용을 막는다. */
function renderGates() {
  const tables = $("tab-tables");
  tables.querySelector(".need-login").hidden = ready();
  tables.querySelector(".need-login-body").hidden = !ready();
  const personal = $("tab-personal");
  personal.querySelector(".need-server").hidden = !!current;
  personal.querySelector(".need-server-body").hidden = !current;
}

$("login").addEventListener("click", async () => {
  loggingIn = true;
  showMessage("브라우저에서 로그인해 주세요. 끝나면 이 창으로 돌아오면 됩니다.", "info");
  await refresh();
  try {
    await invoke("login");
    showMessage("");
  } catch (e) {
    showMessage(`로그인하지 못했습니다: ${e}`);
  } finally {
    loggingIn = false;
    await refresh();
  }
});

$("st-sync-now").addEventListener("click", () =>
  run($("st-sync-now"), async () => {
    setChip($("st-sync"), "동기화 중…", "");
    await invoke("sync_now");
    await refresh();
  }),
);

$("logout").addEventListener("click", () =>
  run($("logout"), async () => {
    await invoke("logout");
    await refresh();
  }),
);
$("account-link").addEventListener("click", () => run($("account-link"), () => invoke("open_account")));

confirmClick($("clear-cache"), "한 번 더 누르면 캐시 비우기", () =>
  run($("clear-cache"), async () => {
    const freed = await invoke("clear_cache");
    showMessage(`캐시 ${bytes(freed)}를 비웠습니다.`, "info");
    await refresh();
  }),
);
confirmClick($("remove"), "한 번 더 누르면 삭제 (로컬 데이터는 남김)", () =>
  run($("remove"), async () => {
    await invoke("remove_server", { purge: false });
    await refresh();
    showTab("home");
  }),
);
confirmClick($("remove-purge"), "한 번 더 누르면 삭제하고 로컬 데이터도 지움", () =>
  run($("remove-purge"), async () => {
    await invoke("remove_server", { purge: true });
    await refresh();
    showTab("home");
  }),
);

/* ---------- 탭 ---------- */

const TABS = ["home", "tables", "personal", "settings"];
let activeTab = "home";

function showTab(name) {
  activeTab = name;
  for (const t of TABS) $(`tab-${t}`).hidden = t !== name;
  for (const b of document.querySelectorAll(".tabs .tab")) {
    const on = b.dataset.tab === name;
    b.classList.toggle("active", on);
    b.setAttribute("aria-selected", on ? "true" : "false");
  }
  try {
    localStorage.setItem("ebms.tab", name);
  } catch {}
  // 탭에 들어올 때만 읽는 것들
  clearInterval(tableTimer);
  tableTimer = null;
  personalOpen = name === "personal" && !!current;
  if (name === "tables" && ready()) {
    loadPre().catch((e) => showMessage(String(e)));
    refreshTables().catch((e) => showMessage(String(e)));
    tableTimer = setInterval(() => refreshTables().catch(() => {}), 2000);
  }
  if (personalOpen) refreshPersonal().catch((e) => showMessage(String(e)));
  window.scrollTo(0, 0);
}

for (const b of document.querySelectorAll(".tabs .tab")) {
  b.addEventListener("click", () => showTab(b.dataset.tab));
}
for (const b of document.querySelectorAll("[data-goto]")) {
  b.addEventListener("click", () => showTab(b.dataset.goto));
}

/** 고른 난이도표(null이면 전곡)로 동기화하면 받을 { chart, pre, total } 바이트. 클라이언트의 sync_charts·sync_pre와 같은 기준.
 * 차트 청크는 서버가 사전 청크와 같은 번호로 묶었을 때(charts_by_pre)만 표에 따라 줄고, 사용자가 고른 표의 곡 청크(user)는 늘 받는다. */
function pendingBytes(p, selected) {
  const pick = selected ? new Set(selected) : null;
  const pre = p.pre
    .filter((c) => !pick || c.tables.some((t) => pick.has(t)))
    .reduce((sum, c) => sum + c.size, 0);
  const chart =
    pick && p.charts_by_pre
      ? p.charts.filter((c) => c.user || c.tables.some((t) => pick.has(t))).reduce((sum, c) => sum + c.size, 0)
      : p.chart_bytes;
  return { chart, pre, total: chart + pre };
}

function pendingText(p, selected) {
  const b = pendingBytes(p, selected);
  if (b.total === 0) return "없음 (이미 모두 받음)";
  return `약 ${bytes(b.total)} (사전 파일 ${bytes(b.pre)} · 차트 ${bytes(b.chart)})`;
}

/** 서버 카드의 받을 용량. 동기화가 끝나면(last_ok_at이 바뀌면) 다시 센다. */
async function cardPending(s) {
  const key = `${s.sync.last_ok_at}|${JSON.stringify(s.pre_tables)}`;
  const hit = pendingCache;
  if (hit && hit.key === key && Date.now() - hit.at < PENDING_TTL_MS) return hit.value;
  const value = await invoke("pending_download");
  pendingCache = { key, at: Date.now(), value };
  return value;
}

/** 미리 받기 범위(난이도표 탭). 서버의 난이도표를 받아 고르게 한다. */
async function loadPre() {
  const pendingReq = invoke("pending_download").catch(() => null);
  const view = await invoke("pre_tables");
  prePending = "loading";
  $("pre-pending").textContent = "받을 용량을 계산하는 중…";
  $("pre-pending").hidden = false;
  pendingReq.then((p) => {
    prePending = p;
    updatePreForm();
  });
  const form = $("pre-form");
  const selected = new Set(view.selected || []);
  form.scope.value = view.selected ? "tables" : "all";
  const items = view.tables.map((t) => {
    const li = document.createElement("li");
    const label = document.createElement("label");
    const box = document.createElement("input");
    box.type = "checkbox";
    box.value = String(t.id);
    box.checked = selected.has(t.id);
    const count = document.createElement("span");
    count.className = "muted";
    count.textContent = ` (${t.songs}곡)`;
    label.append(box, ` ${t.symbol} ${t.name}`, count);
    li.append(label);
    return li;
  });
  $("pre-list").replaceChildren(...items);
  const empty = $("pre-empty");
  empty.textContent = "서버에 등록된 난이도표가 없습니다.";
  empty.hidden = view.tables.length > 0;
  form.querySelector('[value="tables"]').disabled = view.tables.length === 0;
  updatePreForm();
}

function updatePreForm() {
  const form = $("pre-form");
  const byTable = form.scope.value === "tables";
  const boxes = [...$("pre-list").querySelectorAll("input")];
  boxes.forEach((b) => {
    b.disabled = !byTable;
  });
  const checked = boxes.filter((b) => b.checked).map((b) => Number(b.value));
  $("pre-save").disabled = byTable && !checked.length;
  // 계산 중이면 그대로 두고, 세지 못했으면 숨긴다.
  const pending = $("pre-pending");
  if (prePending === "loading") return;
  pending.hidden = !prePending;
  if (prePending) pending.textContent = `저장하면 받을 용량: ${pendingText(prePending, byTable ? checked : null)}`;
}

$("pre-form").addEventListener("change", updatePreForm);

$("pre-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  if (preSaving) return;
  const form = $("pre-form");
  const selected =
    form.scope.value === "tables"
      ? [...$("pre-list").querySelectorAll("input:checked")].map((b) => Number(b.value))
      : null;
  preSaving = true;
  $("pre-save").disabled = true;
  showMessage("미리 받기 범위를 바꿨습니다. 동기화하는 중입니다…", "info");
  pendingCache = null;
  invoke("set_pre_tables", { selected })
    .then(() => showMessage("미리 받기 범위를 바꾸고 동기화했습니다.", "info"))
    .catch((e) => showMessage(String(e)))
    .finally(() => {
      preSaving = false;
      refresh().catch(() => {});
      loadPre().catch(() => {});
    });
});

function tableProgressText(d) {
  const parts = [];
  if (d.running) parts.push(`받는 중 ${d.done} / ${d.total}곡`);
  else if (d.total || d.done) parts.push(`마지막 받기: ${d.done} / ${d.total}곡`);
  if (d.waiting_until) {
    const left = Math.max(0, d.waiting_until - Math.floor(Date.now() / 1000));
    parts.push(`티켓 대기 ${durationText(left)}`);
  }
  if (d.failed) parts.push(`실패 ${d.failed}곡`);
  if (d.not_synced) parts.push(`동기화 전이라 건너뜀 ${d.not_synced}곡`);
  if (d.last_error) parts.push(`마지막 오류: ${d.last_error}`);
  return parts.join(" · ");
}

async function refreshTables() {
  const v = await invoke("user_tables");
  const rows = v.tables.map((t) => {
    const tr = document.createElement("tr");
    const name = document.createElement("td");
    name.textContent = `${t.symbol} ${t.name}`;
    name.title = t.url;
    const songs = document.createElement("td");
    songs.textContent = `${t.songs.length}곡 · ${bytes(t.bytes)} (차트 ${t.matched_charts}/${t.charts})`;
    const td = document.createElement("td");
    const remove = document.createElement("button");
    remove.className = "danger";
    remove.textContent = "빼기";
    confirmClick(remove, "한 번 더", () =>
      run(remove, async () => {
        await invoke("remove_user_table", { url: t.url });
        await refreshTables();
      }),
    );
    td.append(remove);
    tr.append(name, songs, td);
    return tr;
  });
  $("table-rows").replaceChildren(...rows);
  $("table-empty").hidden = v.tables.length > 0;

  // 겹치는 곡은 한 번만 센다. 곡 크기는 표마다 합만 있으므로 겹침이 있으면 "최대"로 보여준다.
  const ids = new Set(v.tables.flatMap((t) => t.songs));
  const sum = v.tables.reduce((a, t) => a + t.bytes, 0);
  const total = $("table-total");
  total.hidden = !v.tables.length;
  const overlap = ids.size < v.tables.reduce((a, t) => a + t.songs.length, 0);
  total.textContent = `모두 ${ids.size}곡, ${overlap ? "최대 " : ""}${bytes(sum)}`;
  if (sum > v.cache_limit) {
    total.textContent += ` · 캐시 용량(${bytes(v.cache_limit)})보다 큽니다. 다른 곡은 캐시에 거의 남지 않습니다.`;
  }

  const d = v.download;
  const progress = $("table-progress");
  progress.textContent = tableProgressText(d);
  progress.hidden = !progress.textContent;
  $("table-start").hidden = d.running;
  $("table-start").disabled = !v.tables.length;
  $("table-stop").hidden = !d.running;
}

$("table-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const button = $("table-form").querySelector("button");
  run(button, async () => {
    showMessage("난이도표를 읽는 중입니다…", "info");
    const t = await invoke("add_user_table", { url: $("table-url").value });
    showMessage(`${t.name}: 서버에 있는 곡 ${t.songs.length}곡 (차트 ${t.matched_charts}/${t.charts})`, "info");
    $("table-url").value = "";
    await refreshTables();
  });
});

$("table-start").addEventListener("click", () =>
  run($("table-start"), async () => {
    await invoke("start_table_download");
    await refreshTables();
  }),
);
$("table-stop").addEventListener("click", () =>
  run($("table-stop"), async () => {
    await invoke("stop_table_download");
    await refreshTables();
  }),
);
$("table-refresh").addEventListener("click", () =>
  run($("table-refresh"), async () => {
    const errors = await invoke("refresh_user_tables");
    showMessage(errors.length ? `읽지 못한 표: ${errors.join("; ")}` : "난이도표를 다시 읽었습니다.", errors.length ? "error" : "info");
    await refreshTables();
  }),
);

async function refreshPersonal() {
  if (!personalOpen) return;
  const charts = await invoke("personal_charts");
  const rows = charts.map((c) => {
    const tr = document.createElement("tr");
    const name = document.createElement("td");
    name.textContent = c.name;
    const song = document.createElement("td");
    song.textContent = c.dir ?? `곡 ${c.song_id} (서버에 없음)`;
    if (!c.dir) song.className = "muted";
    const td = document.createElement("td");
    const remove = document.createElement("button");
    remove.className = "danger";
    remove.textContent = "빼기";
    confirmClick(remove, "한 번 더", () =>
      run(remove, async () => {
        await invoke("remove_personal_chart", { songId: c.song_id, name: c.name });
        await refreshPersonal();
      }),
    );
    td.append(remove);
    tr.append(name, song, td);
    return tr;
  });
  $("personal-rows").replaceChildren(...rows);
  $("personal-empty").hidden = charts.length > 0;
}

let searchTimer;
let searchSeq = 0;
$("personal-search").addEventListener("input", () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(searchSongs, SEARCH_DELAY_MS);
});

async function searchSongs() {
  const query = $("personal-search").value.trim();
  const seq = ++searchSeq;
  $("personal-add").disabled = true;
  const empty = $("personal-songs-empty");
  if (!personalOpen || !query) {
    $("personal-songs").replaceChildren();
    empty.hidden = true;
    return;
  }
  let hits;
  try {
    hits = await invoke("search_songs", { query });
  } catch (e) {
    showMessage(String(e));
    return;
  }
  // 늦게 온 옛 검색 결과는 버린다.
  if (seq !== searchSeq) return;
  const items = hits.map((h) => {
    const li = document.createElement("li");
    const label = document.createElement("label");
    const radio = document.createElement("input");
    radio.type = "radio";
    radio.name = "personal-song";
    radio.value = String(h.song_id);
    label.append(radio, ` ${h.dir}`);
    li.append(label);
    return li;
  });
  $("personal-songs").replaceChildren(...items);
  empty.textContent = hits.length
    ? hits.length >= 50
      ? "결과가 많아 앞의 50곡만 보입니다. 더 자세히 검색해 주세요."
      : ""
    : "맞는 곡이 없습니다. 동기화가 끝났는지 확인해 주세요.";
  empty.hidden = !empty.textContent;
}

$("personal-songs").addEventListener("change", () => {
  $("personal-add").disabled = !$("personal-songs").querySelector("input:checked");
});

$("personal-add").addEventListener("click", () => {
  const picked = $("personal-songs").querySelector("input:checked");
  if (!personalOpen || !picked) return;
  const label = picked.parentElement.textContent.trim();
  run($("personal-add"), async () => {
    try {
      const added = await invoke("add_personal_charts", { songId: Number(picked.value) });
      if (added.length) {
        showMessage(`${label}에 채보 ${added.length}개를 연결했습니다.`, "info");
      }
    } finally {
      await refreshPersonal();
    }
  });
});

async function refresh() {
  const [server, drive] = await Promise.all([invoke("server_info"), invoke("drive_info")]);
  const wasLoggedIn = ready();
  current = server;
  currentDrive = drive;
  renderStatus();
  renderHome();
  renderGates();
  renderServerSettings();
  renderDrive();
  await refreshCacheLimit();
  await refreshPixeldrain();
  await refreshPlayers();
  // 로그인 직후 난이도표 탭에 있었다면 그 내용을 읽는다.
  if (!wasLoggedIn && ready() && activeTab === "tables") showTab("tables");
}

async function refreshDrive() {
  currentDrive = await invoke("drive_info");
  renderDrive();
  renderStatus();
  renderHome();
}

function renderDrive() {
  const d = currentDrive;
  const status = $("drive-status");
  const path = $("drive-path");
  if (document.activeElement !== path) path.value = d.mount_point || "";
  if (!d.supported) {
    status.textContent = "이 OS의 가상 드라이브는 아직 준비 중입니다.";
  } else if (d.mounted) {
    status.textContent = `${d.mount_point}에 연결됨`;
  } else {
    status.textContent = `연결되지 않음${d.error ? `: ${d.error}` : ""}`;
  }
}

$("add-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const button = ev.submitter;
  run(button, async () => {
    const url = $("add-url").value.trim();
    const name = $("add-name").value.trim() || null;
    const s = await invoke("add_server", { url, name });
    $("add-url").value = "";
    $("add-name").value = "";
    if (s.insecure) {
      showMessage(`${s.name} 서버를 추가했습니다. ${INSECURE_TEXT}`);
    } else {
      showMessage(`${s.name} 서버를 추가했습니다. 로그인해 주세요.`, "info");
    }
    await refresh();
  });
});

$("add-db").addEventListener("click", (ev) => {
  run(ev.currentTarget, async () => {
    const name = $("add-name").value.trim() || null;
    const s = await invoke("add_server_db", { name });
    if (!s) return;
    $("add-name").value = "";
    showMessage(`${s.name} DB를 불러왔습니다. 로그인 없이 쓸 수 있습니다.`, "info");
    await refresh();
  });
});

for (const [id, db] of [["use-db", true], ["db-reload", null], ["use-server", false]]) {
  $(id).addEventListener("click", (ev) => {
    run(ev.currentTarget, async () => {
      if (db === null) {
        await invoke("sync_now");
        showMessage("DB 폴더를 다시 읽었습니다.", "info");
      } else {
        const s = await invoke("set_download_source", { db });
        if (!s) return;
        showMessage(db ? "DB 파일에서 받도록 바꿨습니다." : "서버에서 받도록 바꿨습니다. 로그인돼 있어야 합니다.", "info");
      }
      await refresh();
    });
  });
}

$("drive-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  run(ev.submitter, async () => {
    await invoke("set_mount_point", { path: $("drive-path").value });
    $("drive-path").blur();
    await refreshDrive();
  });
});

async function refreshCacheLimit() {
  const input = $("cache-limit");
  if (document.activeElement !== input) input.value = await invoke("cache_limit_gb");
}

$("cache-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  run(ev.submitter, async () => {
    const gb = Number($("cache-limit").value);
    await invoke("set_cache_limit_gb", { gb });
    $("cache-limit").blur();
    showMessage(`캐시 용량을 ${gb} GB로 바꿨습니다.`, "info");
    await refresh();
  });
});

async function refreshPixeldrain() {
  $("pixeldrain-enabled").checked = await invoke("pixeldrain_enabled");
}

$("pixeldrain-enabled").addEventListener("change", (ev) => {
  const enabled = ev.target.checked;
  run(null, async () => {
    try {
      await invoke("set_pixeldrain_enabled", { enabled });
      showMessage(
        enabled
          ? "pixeldrain 다운로드를 켰습니다."
          : "pixeldrain 다운로드를 껐습니다. 서버가 붐빌 때 다운로드가 밀리거나 실패할 수 있습니다.",
        "info",
      );
    } finally {
      await refreshPixeldrain();
    }
  });
});

async function refreshPlayers() {
  const p = await invoke("players");
  $("default-players").textContent = `기본 지원: ${p.defaults.join(", ")}`;
  const items = p.custom.map((path) => {
    const li = document.createElement("li");
    const span = document.createElement("span");
    span.className = "path";
    span.textContent = path;
    const remove = document.createElement("button");
    remove.className = "danger";
    remove.textContent = "빼기";
    confirmClick(remove, "한 번 더 누르면 빼기", () =>
      run(remove, async () => {
        await invoke("remove_custom_player", { path });
        await refreshPlayers();
      }),
    );
    li.append(span, remove);
    return li;
  });
  $("custom-players").replaceChildren(...items);
}

$("add-player").addEventListener("click", () =>
  run($("add-player"), async () => {
    const path = await invoke("add_custom_player");
    if (path) showMessage(`구동기로 추가했습니다: ${path}`, "info");
    await refreshPlayers();
  }),
);

async function showLogPath() {
  const dir = await invoke("log_info");
  $("log-path").textContent = dir
    ? `오류와 다운로드 기록은 이 폴더에 날짜별로 남습니다(최근 7일): ${dir}`
    : "파일 로그를 열지 못해 기록을 남기지 않고 있습니다.";
  $("open-logs").hidden = !dir;
}

$("open-logs").addEventListener("click", () => run($("open-logs"), () => invoke("open_log_dir")));
$("open-licenses").addEventListener("click", () => run($("open-licenses"), () => invoke("open_licenses")));

let startTab = "home";
try {
  const saved = localStorage.getItem("ebms.tab");
  if (TABS.includes(saved)) startTab = saved;
} catch {}
refresh()
  .then(() => showTab(current ? startTab : "home"))
  .catch((e) => {
    showTab("home");
    showMessage(String(e));
  });
showLogPath().catch(() => {});
setInterval(() => {
  if (!loggingIn) refresh().catch(() => {});
}, REFRESH_MS);

// 숨은 개발자 도구. 화면에 여는 버튼은 없다.
document.addEventListener("keydown", (e) => {
  if (e.key !== "F12") return;
  e.preventDefault();
  invoke("open_devtools").catch(() => {});
});

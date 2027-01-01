// Compact dark-first kash-dash router UI matching live kash-dash.jarettrsdunn.workers.dev.
// Security: strict HTML escaping, per-request CSP nonce, ZERO innerHTML sinks, DOM textContent only.
// UX: fast live numbers, smart preselected defaults, ONE obvious primary CTA per view, compact disclosures.
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

import { escapeHtml, safeJsonForScript } from './security.ts';

export interface RenderDashboardOptions {
    nonce: string;
    cluster: string;
    prefillRef: string;
    authenticated: boolean;
    wallet: string | null;
    realm: string | null;
    authorizedRealms: string[];
    fixtureMode: boolean;
}

export function renderDashboardHtml(opts: RenderDashboardOptions): string {
    const bootData = safeJsonForScript({
        cluster: opts.cluster,
        prefillRef: opts.prefillRef,
        authenticated: opts.authenticated,
        wallet: opts.wallet,
        realm: opts.realm,
        authorizedRealms: opts.authorizedRealms,
        fixtureMode: opts.fixtureMode,
    });
    const safeCluster = escapeHtml(opts.cluster);
    const safeRef = escapeHtml(opts.prefillRef);
    const safeNonce = escapeHtml(opts.nonce);
    const safeTitleStatus = opts.authenticated ? 'LIVE REALM' : 'AUTH GATE';
    const safeAuthBadge = opts.authenticated ? 'SIWS VERIFIED' : 'SIGN IN REQUIRED';

    return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover" />
<title>STACC :: PIPELINE ROUTER (${safeTitleStatus})</title>
<meta name="description" content="Auth-scoped Pipeline router dashboard with geometric referral ledger, SlotReferenceFee dual ratchet, LST basket, and Orca config controls." />
<style nonce="${safeNonce}">
  :root{
    --bg:#05060a;--panel:rgba(7,14,15,.82);--fg:#d9ffe9;--dim:#6c8f80;
    --line:rgba(0,255,156,.18);--line-strong:rgba(0,255,156,.44);
    --go:#00ff9c;--warn:#ffb020;--bad:#ff3b5c;--blue:#38bdf8;
  }
  *{box-sizing:border-box;-webkit-tap-highlight-color:transparent}
  html,body{min-height:100%;margin:0}
  body{
    background:radial-gradient(1200px 680px at 50% -10%,#08201a 0%,var(--bg) 62%) fixed;
    color:var(--fg);font-family:ui-monospace,SFMono-Regular,Menlo,monospace;
    letter-spacing:.02em;overflow-x:hidden;
  }
  body::after{
    content:"";position:fixed;inset:0;pointer-events:none;z-index:9;
    background:repeating-linear-gradient(to bottom,rgba(0,255,156,.024) 0 1px,transparent 1px 3px);
    mix-blend-mode:screen;opacity:.32;
  }
  #app{max-width:1180px;margin:0 auto;padding:12px 14px 28px;display:flex;flex-direction:column;gap:10px;position:relative;z-index:2}
  header{display:flex;flex-wrap:wrap;align-items:center;gap:12px;border:1px solid var(--line);border-radius:10px;padding:10px 14px;background:var(--panel)}
  .brand{display:flex;align-items:center;gap:8px;min-width:170px}
  .dot{width:8px;height:8px;border-radius:50%;background:var(--go);box-shadow:0 0 10px var(--go)}
  .dot.warn{background:var(--warn);box-shadow:0 0 10px var(--warn)}
  .brand b{font-size:15px;letter-spacing:.14em}
  .brand small{display:block;font-size:9px;color:var(--dim);letter-spacing:.18em}
  .pills{display:flex;flex-wrap:wrap;gap:6px;align-items:center;margin-left:auto}
  .chip{font-size:9.5px;letter-spacing:.12em;padding:3px 8px;border-radius:999px;border:1px solid var(--line);color:var(--dim);white-space:nowrap}
  .chip.go{color:var(--go);border-color:rgba(0,255,156,.4);background:rgba(0,255,156,.08)}
  .chip.warn{color:var(--warn);border-color:rgba(255,176,32,.4);background:rgba(255,176,32,.08)}
  .chip.blue{color:var(--blue);border-color:rgba(56,189,248,.4);background:rgba(56,189,248,.08)}
  .chip.bad{color:var(--bad);border-color:rgba(255,59,92,.4);background:rgba(255,59,92,.08)}
  nav{display:flex;gap:6px;align-items:center;flex-wrap:wrap}
  nav button{
    background:transparent;color:var(--dim);border:1px solid var(--line);
    border-radius:999px;padding:5px 12px;font:inherit;font-size:10px;letter-spacing:.14em;
    cursor:pointer;transition:border-color .15s,background .15s,color .15s;
  }
  nav button:hover:not(:disabled){border-color:var(--line-strong);color:var(--fg)}
  nav button.on{background:var(--go);color:#04120c;border-color:var(--go);font-weight:700}
  nav button:disabled{opacity:.38;cursor:not-allowed}
  .spacer{margin-left:auto}
  .hero{display:grid;grid-template-columns:repeat(auto-fit,minmax(175px,1fr));gap:8px}
  .card{border:1px solid var(--line);border-radius:10px;padding:12px 14px;background:linear-gradient(180deg,rgba(0,255,156,.05),rgba(4,8,10,.78));display:flex;flex-direction:column;gap:4px}
  .card .k{font-size:9px;letter-spacing:.16em;color:var(--dim)}
  .card .v{font-size:clamp(22px,2.3vw,30px);font-weight:700;font-variant-numeric:tabular-nums;line-height:1.05}
  .card .v.go{color:var(--go)}
  .card .d{font-size:10px;color:var(--dim);font-variant-numeric:tabular-nums}
  .grid2{display:grid;grid-template-columns:minmax(0,1.2fr) minmax(0,.8fr);gap:10px}
  @media(max-width:820px){.grid2{grid-template-columns:1fr}}
  .panel{border:1px solid var(--line);border-radius:10px;padding:14px;background:var(--panel);display:flex;flex-direction:column;gap:10px}
  .panel h2{margin:0;font-size:11px;letter-spacing:.18em;color:var(--dim);display:flex;align-items:center;justify-content:space-between}
  .cta{
    background:var(--go);color:#04120c;border:0;border-radius:8px;padding:11px 16px;
    font:inherit;font-size:12px;font-weight:800;letter-spacing:.14em;cursor:pointer;
    transition:transform .08s,filter .15s;text-transform:uppercase;
  }
  .cta:hover:not(:disabled){filter:brightness(1.08)}
  .cta:active:not(:disabled){transform:translateY(1px)}
  .cta:disabled{opacity:.42;cursor:not-allowed}
  .cta.ghost{background:transparent;color:var(--fg);border:1px solid var(--line-strong);font-weight:600;padding:8px 12px;font-size:10.5px}
  .cta.danger{background:var(--bad);color:#fff}
  .row{display:flex;gap:8px;align-items:center;flex-wrap:wrap}
  label.fld{display:flex;flex-direction:column;gap:4px;font-size:9px;letter-spacing:.14em;color:var(--dim);flex:1;min-width:130px}
  input,select{
    background:#03080a;color:var(--fg);border:1px solid var(--line);border-radius:7px;
    padding:8px 10px;font:inherit;font-size:12px;font-variant-numeric:tabular-nums;outline:none;
  }
  input:focus,select:focus{border-color:var(--go)}
  .disc{
    font-size:10px;color:var(--dim);border-left:2px solid var(--go);padding:6px 10px;
    background:rgba(0,255,156,.04);border-radius:0 6px 6px 0;line-height:1.45;font-variant-numeric:tabular-nums;
  }
  .ladder{display:flex;flex-direction:column;gap:5px}
  .bar-row{display:grid;grid-template-columns:56px 1fr 84px;gap:8px;align-items:center;font-size:10px;font-variant-numeric:tabular-nums}
  .bar-track{height:10px;background:rgba(255,255,255,.06);border-radius:999px;overflow:hidden}
  .bar-fill{height:100%;background:linear-gradient(90deg,var(--go),var(--blue));border-radius:999px}
  .tbl{width:100%;border-collapse:collapse;font-size:10.5px;font-variant-numeric:tabular-nums}
  .tbl th{text-align:left;color:var(--dim);font-size:9px;letter-spacing:.14em;padding:5px 6px;border-bottom:1px solid var(--line)}
  .tbl td{padding:7px 6px;border-bottom:1px solid rgba(0,255,156,.08);white-space:nowrap}
  .gate{
    border:1px solid var(--line-strong);border-radius:12px;padding:24px;background:var(--panel);
    display:flex;flex-direction:column;gap:14px;max-width:600px;margin:28px auto;
  }
  .gate h1{margin:0;font-size:22px;letter-spacing:.08em}
  .status{font-size:11px;min-height:18px;color:var(--go);word-break:break-word}
  .status.err{color:var(--bad)}
  .hidden{display:none!important}
  footer{display:flex;justify-content:space-between;flex-wrap:wrap;gap:8px;font-size:9.5px;color:var(--dim);border-top:1px solid var(--line);padding-top:10px;margin-top:8px}
  a{color:var(--go);text-decoration:none}
</style>
</head>
<body>
<div id="app">
  <header>
    <div class="brand">
      <span id="hb" class="dot ${opts.authenticated ? '' : 'warn'}"></span>
      <div>
        <b>STACC :: ROUTER</b>
        <small>PIPELINE / REALM CONTROL</small>
      </div>
    </div>
    <div class="pills">
      <span class="chip blue">${safeCluster}</span>
      <span class="chip warn">FIXTURE PREVIEW</span>
      <span id="auth-chip" class="chip ${opts.authenticated ? 'go' : 'bad'}">${safeAuthBadge}</span>
      <span id="wallet-chip" class="chip ${opts.wallet ? 'go' : 'hidden'}">${escapeHtml(opts.wallet ? opts.wallet.slice(0, 6) + '..' + opts.wallet.slice(-4) : '')}</span>
    </div>
  </header>

  <section id="gate-view" class="gate ${opts.authenticated ? 'hidden' : ''}">
    <div class="row">
      <span class="chip go">SIWS ED25519</span>
      <span class="chip blue">HttpOnly; SameSite=Strict</span>
      <span class="chip">ZERO CUSTODY</span>
    </div>
    <h1>Sign in to your realm</h1>
    <div class="hero">
      <div class="card"><span class="k">ROUTER FEE</span><span class="v go">1 bp</span><span class="d">vs 25 bp legacy/hop</span></div>
      <div class="card"><span class="k">REFERRAL TREE</span><span class="v">50%</span><span class="d">r = 1/2 geometric</span></div>
      <div class="card"><span class="k">ORCA CONFIGS</span><span class="v">384</span><span class="d">1,832 pools (1 bp)</span></div>
    </div>
    <div class="row">
      <label class="fld">REQUESTED REALM
        <select id="gate-realm">
          <option value="trader" selected>TRADER (own swaps &amp; tree)</option>
          <option value="strategy_creator">CREATOR (own markets)</option>
          <option value="config_admin">ADMIN (WhirlpoolsConfig)</option>
        </select>
      </label>
      <label class="fld">REFERRER PREFILL (?ref=)
        <input id="gate-ref" type="text" readonly value="${safeRef}" placeholder="optional" />
      </label>
    </div>
    <button id="btn-siws" class="cta" type="button">Connect Wallet (SIWS)</button>
    <div class="disc">
      Auth: Ed25519 signed SIWS challenge-nonce (5m TTL, single-use, domain-bound). Zero wallet data is returned before auth. Signer truth: session creates unsigned tx intents only; keys stay in your wallet.
    </div>
    <div id="gate-status" class="status"></div>
  </section>

  <div id="dash-shell" class="${opts.authenticated ? '' : 'hidden'}">
    <nav id="realm-nav">
      <button type="button" data-tab="trader" class="on">TRADER</button>
      <button type="button" data-tab="strategy_creator" id="tab-creator" disabled>CREATOR</button>
      <button type="button" data-tab="config_admin" id="tab-admin" disabled>ADMIN</button>
      <span class="spacer"></span>
      <button type="button" id="btn-logout">SIGN OUT</button>
    </nav>

    <section id="view-trader">
      <div class="hero">
        <div class="card"><span class="k">CLAIMABLE FEES</span><span class="v go" id="t-claimable">-</span><span class="d" id="t-claimable-sub">deferred geometric sum 1/2^k</span></div>
        <div class="card"><span class="k">LIVE SLOT FEE</span><span class="v go" id="t-fee">-</span><span class="d" id="t-fee-delta">vs 25 bp legacy</span></div>
        <div class="card"><span class="k">DOWNSTREAM TREE</span><span class="v" id="t-subtree">-</span><span class="d" id="t-depth">depth -</span></div>
        <div class="card"><span class="k">SOL BALANCE</span><span class="v" id="t-sol">-</span><span class="d" id="t-jito">jitoSOL -</span></div>
      </div>

      <div class="grid2">
        <div class="panel">
          <h2><span>FAST SWAP</span><span class="chip go" id="t-bystander">BYSTANDER IMMUNE</span></h2>
          <div class="row">
            <label class="fld">AMOUNT (LAMPORTS)
              <input id="sw-amt" type="text" value="1000000000" inputmode="numeric" />
            </label>
            <label class="fld">HOPS (OncePerRoute)
              <select id="sw-hops">
                <option value="1">1 hop</option>
                <option value="2" selected>2 hops (SOL-&gt;jitoSOL-&gt;mSOL)</option>
                <option value="3">3 hops</option>
                <option value="4">4 hops</option>
              </select>
            </label>
            <label class="fld">SLIPPAGE (BPS)
              <input id="sw-slip" type="number" min="1" max="500" value="50" />
            </label>
          </div>
          <button id="btn-swap" class="cta" type="button">Swap via Router</button>
          <div class="disc" id="sw-disc">
            Fee: 1 bp OncePerRoute (legacy 50 bp for 2 hops). Slippage: 50 bps. Signer: your wallet signs returned unsigned intent; zero custody.
          </div>
          <div id="sw-status" class="status"></div>
        </div>

        <div class="panel">
          <h2><span>GEOMETRIC TREE (r = 1/2)</span><span class="chip blue" id="t-conserved">CONSERVED</span></h2>
          <div id="t-ladder" class="ladder"></div>
          <div class="row">
            <input id="ref-link" type="text" readonly value="" aria-label="Referral link" style="flex:1" />
            <button id="btn-copy-ref" class="cta ghost" type="button">COPY LINK</button>
          </div>
          <div class="row">
            <input id="bind-parent" type="text" value="${safeRef}" placeholder="Parent wallet pubkey" style="flex:1" />
            <button id="btn-bind" class="cta ghost" type="button">Bind Referrer</button>
          </div>
          <button id="btn-claim" class="cta" type="button">Claim Fees</button>
          <div class="disc" id="ref-disc">
            Pull claim: CEI debit before transfer. Tree cycle-proof via monotonic bind_seq. Dust short-circuits at &lt;= 1 unit.
          </div>
        </div>
      </div>

      <div class="panel">
        <h2><span>OWN SWAPS (STRICT TENANT SCOPE)</span><span class="chip" id="t-swap-count">0</span></h2>
        <table class="tbl">
          <thead><tr><th>SLOT</th><th>ROUTE</th><th>IN</th><th>OUT</th><th>FEE</th><th>SAVED</th></tr></thead>
          <tbody id="t-swaps-body"></tbody>
        </table>
      </div>
    </section>

    <section id="view-strategy_creator" class="hidden">
      <div class="hero">
        <div class="card"><span class="k">OWN MARKETS</span><span class="v go" id="c-count">0</span><span class="d">creator-scoped only</span></div>
        <div class="card"><span class="k">24H VOLUME</span><span class="v" id="c-vol">$0</span><span class="d">fixture preview</span></div>
        <div class="card"><span class="k">DEFAULT FEE TIER</span><span class="v go" id="c-tier">1 bp</span><span class="d">max 25 bp cap</span></div>
      </div>
      <div class="panel">
        <h2><span>STRATEGY MARKETS</span><span class="chip go">CREATOR REALM</span></h2>
        <table class="tbl">
          <thead><tr><th>MARKET</th><th>TYPE</th><th>FEE BPS</th><th>REF SHARE</th><th>FLAGS</th><th>HEALTH</th></tr></thead>
          <tbody id="c-markets-body"></tbody>
        </table>
        <div class="row">
          <label class="fld">MARKET ID<select id="c-market-id"></select></label>
          <label class="fld">FEE TIER (0-25 BPS)<input id="c-fee-bps" type="number" min="0" max="25" value="1" /></label>
          <label class="fld">CREATOR SHARE (0-5000 BPS)<input id="c-share-bps" type="number" min="0" max="5000" value="1500" /></label>
        </div>
        <button id="btn-creator-save" class="cta" type="button">Update Strategy Tier</button>
        <div class="disc">Realm: strategy_creator only. Returns unsigned tx intent for market authority; cannot view or edit other creators.</div>
        <div id="c-status" class="status"></div>
      </div>
    </section>

    <section id="view-config_admin" class="hidden">
      <div class="hero">
        <div class="card"><span class="k">GRANDFATHERED CONFIGS</span><span class="v go" id="a-total">384</span><span class="d">stacc-controlled</span></div>
        <div class="card"><span class="k">ORCA POOLS</span><span class="v" id="a-pools">1,832</span><span class="d" id="a-std">1,649 std / 183 adaptive skip</span></div>
        <div class="card"><span class="k">PROTOCOL FEE</span><span class="v go" id="a-proto">1 bp</span><span class="d">vs 2,500 bp legacy</span></div>
      </div>
      <div class="panel">
        <h2><span>WHIRLPOOLS CONFIG REGISTRY</span><span class="chip go">CONFIG_ADMIN</span></h2>
        <table class="tbl">
          <thead><tr><th>CONFIG</th><th>PROTO FEE</th><th>REWARD AUTH</th><th>POOLS</th><th>PAUSED</th><th>ACCESS</th></tr></thead>
          <tbody id="a-configs-body"></tbody>
        </table>
        <div class="row">
          <label class="fld">CONFIG ADDRESS<select id="a-cfg-id"></select></label>
          <label class="fld">PROTOCOL FEE RATE (0-2500)<input id="a-proto-rate" type="number" min="0" max="2500" value="1" /></label>
          <label class="fld">PAUSE STATE
            <select id="a-paused"><option value="false" selected>ACTIVE</option><option value="true">PAUSED</option></select>
          </label>
        </div>
        <button id="btn-admin-save" class="cta" type="button">Update Config Authority</button>
        <div class="disc">Realm: config_admin only (stacc authority). Zero private keys stored; returns unsigned Orca tx intent.</div>
        <div id="a-status" class="status"></div>
      </div>
    </section>
  </div>

  <footer>
    <span>@staccoverflow (staccDOTsol) | Apache-2.0</span>
    <span><a href="/health">/health</a> | Non-custodial SIWS | Fixture preview mode</span>
  </footer>
</div>

<script nonce="${safeNonce}">
(function(){
  "use strict";
  const BOOT = ${bootData};
  let csrfToken = "";
  let currentTab = BOOT.realm || "trader";

  function el(tag, props, children){
    const n = document.createElement(tag);
    if (props){
      for (const [k, v] of Object.entries(props)){
        if (k === "className") n.className = String(v);
        else if (k === "text") n.textContent = String(v);
        else n.setAttribute(k, String(v));
      }
    }
    if (children){
      for (const c of children){
        if (c !== null && c !== undefined) n.appendChild(typeof c === "string" ? document.createTextNode(c) : c);
      }
    }
    return n;
  }

  function clearNode(node){
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function setStatus(id, msg, isErr){
    const node = document.getElementById(id);
    if (!node) return;
    node.textContent = msg;
    node.className = isErr ? "status err" : "status";
  }

  function fmtSol(lamportsStr){
    try {
      const n = BigInt(lamportsStr || "0");
      const whole = n / 1000000000n;
      const frac = String(n % 1000000000n).padStart(9, "0").slice(0, 4);
      return whole.toString() + "." + frac + " SOL";
    } catch { return "0.0000 SOL"; }
  }

  async function api(path, opts){
    const headers = Object.assign({ "Accept": "application/json" }, (opts && opts.headers) || {});
    if (opts && opts.method === "POST"){
      headers["Content-Type"] = "application/json";
      if (csrfToken) headers["x-csrf-token"] = csrfToken;
    }
    const res = await fetch(path, Object.assign({ credentials: "same-origin", headers }, opts || {}));
    const data = await res.json().catch(() => ({ ok: false, error: "bad_json" }));
    return { status: res.status, data };
  }

  function base58Encode(bytes){
    const A = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let z = 0; while (z < bytes.length && bytes[z] === 0) z++;
    const d = [];
    for (let i = z; i < bytes.length; i++){
      let c = bytes[i];
      for (let j = 0; j < d.length; j++){ c += d[j] << 8; d[j] = c % 58; c = (c / 58) | 0; }
      while (c > 0){ d.push(c % 58); c = (c / 58) | 0; }
    }
    let s = "1".repeat(z);
    for (let i = d.length - 1; i >= 0; i--) s += A[d[i]];
    return s;
  }

  function applyRealms(realms){
    const hasCreator = realms.includes("strategy_creator");
    const hasAdmin = realms.includes("config_admin");
    const tc = document.getElementById("tab-creator");
    const ta = document.getElementById("tab-admin");
    if (tc) tc.disabled = !hasCreator;
    if (ta) ta.disabled = !hasAdmin;
  }

  function switchTab(tab){
    currentTab = tab;
    for (const btn of document.querySelectorAll("#realm-nav button[data-tab]")){
      btn.classList.toggle("on", btn.getAttribute("data-tab") === tab);
    }
    for (const id of ["trader", "strategy_creator", "config_admin"]){
      const sec = document.getElementById("view-" + id);
      if (sec) sec.classList.toggle("hidden", id !== tab);
    }
    if (tab === "trader") loadTrader();
    if (tab === "strategy_creator") loadCreator();
    if (tab === "config_admin") loadAdmin();
  }

  async function loadTrader(){
    const { status, data } = await api("/api/trader/dashboard");
    if (status === 401){ showGate(); return; }
    if (!data.ok){ setStatus("sw-status", data.error || "failed", true); return; }
    const t = data.trader;
    const r = data.ratchet;
    document.getElementById("t-claimable").textContent = fmtSol(t.claimableLamports);
    document.getElementById("t-claimable-sub").textContent = "pending " + fmtSol(t.pendingUpstreamLamports);
    document.getElementById("t-fee").textContent = r.currentFeeBps + " bp";
    document.getElementById("t-fee-delta").textContent = "saves " + (r.legacyFeeBps - r.currentFeeBps) + " bp vs legacy";
    document.getElementById("t-subtree").textContent = String(t.subtreeCount);
    document.getElementById("t-depth").textContent = "depth " + t.subtreeDepth + " (O(1) deferred)";
    document.getElementById("t-sol").textContent = fmtSol(t.solBalanceLamports);
    document.getElementById("t-jito").textContent = "jitoSOL " + fmtSol(t.jitoSolBalanceLamports).replace(" SOL", "");
    document.getElementById("t-bystander").textContent = r.bystanderImmune ? "BYSTANDER IMMUNE" : "REPEAT ACTOR";
    document.getElementById("ref-link").value = window.location.origin + "/?ref=" + t.wallet;
    if (t.parentReferrer) document.getElementById("bind-parent").value = t.parentReferrer;

    const ladder = document.getElementById("t-ladder");
    clearNode(ladder);
    const feeBig = BigInt(data.geometricPreview.feeAmount || "1");
    for (const s of data.geometricPreview.steps){
      const pct = feeBig > 0n ? Number((BigInt(s.earn) * 1000n) / feeBig) / 10 : 0;
      const fill = el("div", { className: "bar-fill" });
      fill.style.width = Math.max(2, Math.min(100, pct)) + "%";
      ladder.appendChild(el("div", { className: "bar-row" }, [
        el("span", { text: "L" + (s.level + 1) }),
        el("div", { className: "bar-track" }, [fill]),
        el("span", { text: pct.toFixed(1) + "%" }),
      ]));
    }
    const dustRow = el("div", { className: "bar-row" }, [
      el("span", { text: "DUST" }),
      el("span", { text: data.geometricPreview.residualDust + " lamports" }),
      el("span", { text: data.geometricPreview.conserved ? "EXACT" : "ERR" }),
    ]);
    ladder.appendChild(dustRow);

    const tbody = document.getElementById("t-swaps-body");
    clearNode(tbody);
    document.getElementById("t-swap-count").textContent = String(t.recentSwaps.length);
    for (const sw of t.recentSwaps){
      tbody.appendChild(el("tr", {}, [
        el("td", { text: String(sw.slot) }),
        el("td", { text: sw.routeLabel }),
        el("td", { text: sw.amountIn + " " + sw.inputSymbol }),
        el("td", { text: sw.amountOut + " " + sw.outputSymbol }),
        el("td", { text: sw.pipelineFeeBps + " bp" }),
        el("td", { text: "-" + sw.savingsBps + " bp" }),
      ]));
    }
  }

  async function loadCreator(){
    const { status, data } = await api("/api/creator/markets");
    if (status !== 200 || !data.ok){ setStatus("c-status", data.error || "forbidden", true); return; }
    document.getElementById("c-count").textContent = String(data.markets.length);
    const totalVol = data.markets.reduce((acc, m) => acc + Number(m.volume24hUsd || 0), 0);
    document.getElementById("c-vol").textContent = "$" + totalVol.toLocaleString("en-US");
    const tbody = document.getElementById("c-markets-body");
    const sel = document.getElementById("c-market-id");
    clearNode(tbody); clearNode(sel);
    for (const m of data.markets){
      tbody.appendChild(el("tr", {}, [
        el("td", { text: m.name }),
        el("td", { text: m.strategyType }),
        el("td", { text: m.feeTierBps + " bp" }),
        el("td", { text: m.creatorShareBps + " bp" }),
        el("td", { text: m.trustFlags.join(", ") }),
        el("td", { text: m.health }),
      ]));
      sel.appendChild(el("option", { value: m.marketId, text: m.name }));
    }
  }

  async function loadAdmin(){
    const { status, data } = await api("/api/admin/configs");
    if (status !== 200 || !data.ok){ setStatus("a-status", data.error || "forbidden", true); return; }
    document.getElementById("a-total").textContent = String(data.summary.totalConfigs);
    document.getElementById("a-pools").textContent = data.summary.totalPools.toLocaleString("en-US");
    document.getElementById("a-std").textContent = data.summary.standardPoolsManifested + " std / " + data.summary.adaptiveSkippedPools + " adaptive skip";
    const tbody = document.getElementById("a-configs-body");
    const sel = document.getElementById("a-cfg-id");
    clearNode(tbody); clearNode(sel);
    for (const c of data.configs){
      tbody.appendChild(el("tr", {}, [
        el("td", { text: c.configAddress.slice(0, 12) + ".." }),
        el("td", { text: c.protocolFeeRate + " bp" }),
        el("td", { text: c.rewardEmissionsSuperAuthority ? "set" : "none" }),
        el("td", { text: c.standardPoolsCount + "/" + c.poolsCount }),
        el("td", { text: c.paused ? "YES" : "NO" }),
        el("td", { text: c.permissionedSwapOnly ? "gated" : "open" }),
      ]));
      sel.appendChild(el("option", { value: c.configAddress, text: c.configAddress }));
    }
  }

  function showGate(){
    document.getElementById("gate-view").classList.remove("hidden");
    document.getElementById("dash-shell").classList.add("hidden");
    document.getElementById("auth-chip").textContent = "SIGN IN REQUIRED";
    document.getElementById("auth-chip").className = "chip bad";
  }

  function showDash(session){
    csrfToken = session.csrfToken || "";
    document.getElementById("gate-view").classList.add("hidden");
    document.getElementById("dash-shell").classList.remove("hidden");
    document.getElementById("auth-chip").textContent = "SIWS VERIFIED";
    document.getElementById("auth-chip").className = "chip go";
    const wc = document.getElementById("wallet-chip");
    wc.textContent = session.wallet.slice(0, 6) + ".." + session.wallet.slice(-4);
    wc.className = "chip go";
    applyRealms(session.authorizedRealms || ["trader"]);
    switchTab(session.realm || "trader");
  }

  document.getElementById("btn-siws").addEventListener("click", async () => {
    const provider = window.solana;
    if (!provider || typeof provider.connect !== "function" || typeof provider.signMessage !== "function"){
      setStatus("gate-status", "Install Phantom/Solflare (window.solana.signMessage) to sign SIWS.", true);
      return;
    }
    try {
      setStatus("gate-status", "Connecting wallet...", false);
      const conn = await provider.connect();
      const wallet = conn.publicKey.toBase58();
      const realm = document.getElementById("gate-realm").value;
      const chRes = await api("/api/auth/challenge", {
        method: "POST",
        body: JSON.stringify({ wallet, realm }),
      });
      if (!chRes.data.ok){ setStatus("gate-status", chRes.data.error || "challenge_failed", true); return; }
      const msgBytes = new TextEncoder().encode(chRes.data.message);
      const signed = await provider.signMessage(msgBytes, "utf8");
      const sigBytes = signed.signature || signed;
      const signature = base58Encode(sigBytes instanceof Uint8Array ? sigBytes : new Uint8Array(sigBytes));
      const vRes = await api("/api/auth/verify", {
        method: "POST",
        body: JSON.stringify({ wallet, message: chRes.data.message, signature, nonce: chRes.data.nonce }),
      });
      if (!vRes.data.ok){ setStatus("gate-status", vRes.data.error || "verify_failed", true); return; }
      showDash(vRes.data.session);
    } catch (err){
      setStatus("gate-status", String(err && err.message ? err.message : err), true);
    }
  });

  document.getElementById("btn-logout").addEventListener("click", async () => {
    await api("/api/auth/logout", { method: "POST", body: "{}" });
    csrfToken = "";
    showGate();
  });

  for (const btn of document.querySelectorAll("#realm-nav button[data-tab]")){
    btn.addEventListener("click", () => { if (!btn.disabled) switchTab(btn.getAttribute("data-tab")); });
  }

  document.getElementById("btn-copy-ref").addEventListener("click", async () => {
    const val = document.getElementById("ref-link").value;
    if (navigator.clipboard && val) await navigator.clipboard.writeText(val);
    setStatus("sw-status", "Referral link copied.", false);
  });

  document.getElementById("btn-bind").addEventListener("click", async () => {
    const parentReferrer = document.getElementById("bind-parent").value.trim();
    const { data } = await api("/api/trader/bind-referrer", { method: "POST", body: JSON.stringify({ parentReferrer }) });
    if (!data.ok){ setStatus("sw-status", data.error || "bind_failed", true); return; }
    setStatus("sw-status", "Unsigned bind intent ready: " + data.intent.summary, false);
    loadTrader();
  });

  document.getElementById("btn-claim").addEventListener("click", async () => {
    const { data } = await api("/api/trader/claim-fees", { method: "POST", body: "{}" });
    if (!data.ok){ setStatus("sw-status", data.error || "claim_failed", true); return; }
    setStatus("sw-status", "Unsigned claim intent ready: " + data.intent.summary, false);
  });

  document.getElementById("btn-swap").addEventListener("click", async () => {
    const amountIn = document.getElementById("sw-amt").value.trim();
    const hops = Number(document.getElementById("sw-hops").value);
    const slippageBps = Number(document.getElementById("sw-slip").value);
    const { data } = await api("/api/trader/swap", { method: "POST", body: JSON.stringify({ amountIn, hops, slippageBps }) });
    if (!data.ok){ setStatus("sw-status", data.error || "swap_failed", true); return; }
    document.getElementById("sw-disc").textContent =
      "Fee: " + data.quote.feeBps + " bp (legacy " + data.quote.legacyFeeBps + " bp, saved " + data.quote.savingsBps + " bp) | Slippage: " + slippageBps + " bp | Unsigned intent only; keys stay in wallet.";
    setStatus("sw-status", "Unsigned swap intent ready: " + data.intent.summary, false);
  });

  document.getElementById("btn-creator-save").addEventListener("click", async () => {
    const marketId = document.getElementById("c-market-id").value;
    const feeTierBps = Number(document.getElementById("c-fee-bps").value);
    const creatorShareBps = Number(document.getElementById("c-share-bps").value);
    const { data } = await api("/api/creator/config", { method: "POST", body: JSON.stringify({ marketId, feeTierBps, creatorShareBps, passthroughOnIntegrator: true }) });
    if (!data.ok){ setStatus("c-status", data.error || "update_failed", true); return; }
    setStatus("c-status", "Unsigned creator config intent ready: " + data.intent.summary, false);
    loadCreator();
  });

  document.getElementById("btn-admin-save").addEventListener("click", async () => {
    const configAddress = document.getElementById("a-cfg-id").value;
    const protocolFeeRate = Number(document.getElementById("a-proto-rate").value);
    const paused = document.getElementById("a-paused").value === "true";
    const { data } = await api("/api/admin/config", { method: "POST", body: JSON.stringify({ configAddress, protocolFeeRate, paused, permissionedSwapOnly: false }) });
    if (!data.ok){ setStatus("a-status", data.error || "update_failed", true); return; }
    setStatus("a-status", "Unsigned admin config intent ready: " + data.intent.summary, false);
    loadAdmin();
  });

  if (BOOT.authenticated){
    api("/api/auth/session").then(({ data }) => {
      if (data.ok) showDash(data.session);
      else showGate();
    });
  }
})();
</script>
</body>
</html>`;
}

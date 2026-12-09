const $ = id => document.getElementById(id);

const rpcBase = () => $('rpc-url').value.trim().replace(/\/$/, '');

function showBanner(text, tone = 'ok') {
  const el = $('global-banner');
  el.textContent = text;
  el.className = `banner show ${tone}`;
}

async function api(path, body = undefined) {
  const opts =
    body === undefined
      ? { method: 'GET' }
      : {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body),
        };
  const res = await fetch(`${rpcBase()}${path}`, opts);
  const txt = await res.text();
  let json = null;
  try {
    json = JSON.parse(txt);
  } catch {
    // non-json error body
  }
  return { ok: res.ok, status: res.status, text: txt, json };
}

function statCard(label, value, sub = '') {
  return `<div class="card"><div class="stat-label">${label}</div><div class="stat-val">${value}</div>${
    sub ? `<div class="mono muted">${sub}</div>` : ''
  }</div>`;
}

// Tabs
for (const btn of document.querySelectorAll('nav.tabs button')) {
  btn.addEventListener('click', () => {
    for (const b of document.querySelectorAll('nav.tabs button')) b.classList.remove('active');
    for (const p of document.querySelectorAll('.tab-panel')) p.classList.remove('active');
    btn.classList.add('active');
    $(`tab-${btn.dataset.tab}`).classList.add('active');
  });
}

// Refresh all live telemetry
async function refreshAll() {
  try {
    const [st, esc, evm, tape, reg, toks] = await Promise.all([
      api('/status'),
      api('/escrow/info'),
      api('/evm/info'),
      api('/chain/tape'),
      api('/registry.json'),
      api('/launch/tokens'),
    ]);

    if (st.ok && st.json) {
      const s = st.json;
      $('conn-badge').textContent = `LIVE · h=${s.height} · v=${s.view}`;
      $('conn-badge').className = 'badge ok';
      $('overview-stats').innerHTML = [
        statCard('Simplex Height / View', `${s.height} / ${s.view}`, `Epoch ${s.epoch}`),
        statCard('Anchor Root', `${(s.anchor_root || '').slice(0, 14)}…`, `Notes: ${s.note_count ?? 0}`),
        statCard('Nullifiers', `${s.nullifier_count ?? 0}`, `Validators: ${s.validators ?? 7}`),
        statCard('ZODA Root', `${(s.zoda_root || 'n/a').slice(0, 14)}…`, `${s.chain_id || 'penumbra-1'}`),
      ].join('');
      $('status-json').textContent = JSON.stringify(s, null, 2);
    } else {
      $('conn-badge').textContent = `OFFLINE (${st.status})`;
      $('conn-badge').className = 'badge err';
    }

    if (tape.ok && tape.json) {
      const evs = Array.isArray(tape.json) ? tape.json : tape.json.events || [];
      $('tape-count').textContent = `${evs.length} events`;
      $('tape-body').innerHTML = evs
        .slice(0, 40)
        .map(
          e =>
            `<tr><td>${e.id ?? ''}</td><td><span class="badge">${e.kind ?? ''}</span></td><td>${
              e.summary ?? e.message ?? JSON.stringify(e)
            }</td></tr>`,
        )
        .join('');
    }

    if (esc.ok && esc.json) {
      const e = esc.json;
      const sb = e.security_budget || {};
      $('vault-stats').innerHTML = [
        statCard(
          'FROST Custody Threshold',
          `${e.threshold}-of-${e.total_shares}`,
          `Epoch ${e.epoch} · Quantum-Recoverable`,
        ),
        statCard(
          'Zcash Orchard Commitment',
          e.zcash_quantum_recoverable ? 'ACTIVE' : 'OFF',
          (e.zcash_qr_commitment || '').slice(0, 20) + '…',
        ),
        statCard(
          'Bitcoin TapLeaf Root',
          e.bitcoin_quantum_recoverable ? 'ACTIVE' : 'OFF',
          (e.bitcoin_pq_tapleaf_root || '').slice(0, 20) + '…',
        ),
        statCard(
          'Security Budget / MintCap',
          `${sb.collateralization_ratio_bps ? (sb.collateralization_ratio_bps / 100).toFixed(0) + '%' : 'OK'}`,
          `Deposits: ${(e.deposits || []).length} · Withdrawals: ${(e.withdrawals || []).length}`,
        ),
      ].join('');
      const rooms = e.rooms || [];
      $('rooms-list').innerHTML = rooms.length
        ? rooms
            .map(
              r =>
                `<div style="padding:6px 0;border-bottom:1px solid var(--border);display:flex;justify-content:space-between;align-items:center;gap:8px">
                  <span>${r.label} (${r.chain} · ${r.pot_amount} · ${r.status})</span>
                  ${
                    r.status === 'Open'
                      ? `<button data-settle="${r.room_id}" class="teal">Settle Dispute</button>`
                      : ''
                  }
                </div>`,
            )
            .join('')
        : 'No open 2-of-3 rooms yet.';
      for (const b of document.querySelectorAll('[data-settle]')) {
        b.addEventListener('click', async () => {
          const r = await api('/escrow/room/settle', {
            room_id: b.dataset.settle,
            mode: 'dispute',
            winner_seat: 0,
            transcript_note: 'Penumbra validator dispute resolution test',
          });
          showBanner(r.ok ? `Room settled: ${b.dataset.settle}` : r.text, r.ok ? 'ok' : 'err');
          refreshAll();
        });
      }
    }

    if (evm.ok && evm.json) {
      const chains = evm.json.chains || [];
      $('evm-chains-grid').innerHTML = chains
        .map(c =>
          statCard(
            `${c.name} (${c.chain_id})`,
            c.supported_assets.join(' · '),
            `Vault: ${c.vault_contract.slice(0, 14)}…`,
          ),
        )
        .join('');
    }

    if (reg.ok && reg.json) {
      $('registry-json').textContent = JSON.stringify(reg.json, null, 2);
    }

    if (toks.ok && toks.json) {
      const list = Array.isArray(toks.json) ? toks.json : toks.json.tokens || [];
      const sel = $('launch-token-select');
      const prev = sel.value;
      sel.innerHTML = list
        .map(t => `<option value="${t.token_id}">$${t.symbol} — ${t.name} (${t.quote_asset})</option>`)
        .join('');
      if (prev && list.some(t => t.token_id === prev)) sel.value = prev;
    }
  } catch (err) {
    $('conn-badge').textContent = 'RPC UNREACHABLE';
    $('conn-badge').className = 'badge err';
    showBanner(`RPC error: ${err.message}`, 'err');
  }
}

$('btn-refresh').addEventListener('click', refreshAll);

$('btn-zoda').addEventListener('click', async () => {
  const r = await api('/zoda_verify_latest');
  $('zoda-out').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
});

// ---- PQ WASM Prover ----
let wasm = null;
let seedHex = localStorage.getItem('pq_dash_seed') || '';
let notes = JSON.parse(localStorage.getItem('pq_dash_notes') || '[]');

function renderNotesSummary() {
  localStorage.setItem('pq_dash_notes', JSON.stringify(notes));
  const unspent = notes.filter(n => !n.spent);
  $('pq-notes-summary').textContent = `Local test notes: ${unspent.length} unspent / ${notes.length} total`;
}

async function initWasm() {
  try {
    const mod = await import('./pq-wasm/penumbra_pq_wasm.js');
    await mod.default('./pq-wasm/penumbra_pq_wasm_bg.wasm');
    wasm = mod;
    const w = JSON.parse(wasm.pq_init_wallet(seedHex));
    seedHex = w.seed_hex;
    localStorage.setItem('pq_dash_seed', seedHex);
    $('pq-addr').value = w.address;
    $('wasm-badge').textContent = 'pq-wasm READY (R1CS + Ligerito)';
    $('wasm-badge').className = 'badge ok';
    renderNotesSummary();
  } catch (err) {
    $('wasm-badge').textContent = 'pq-wasm ERROR';
    $('wasm-badge').className = 'badge err';
    $('prover-log').textContent = `Failed to load pq-wasm: ${err.message}`;
  }
}

$('btn-pq-reset').addEventListener('click', () => {
  localStorage.removeItem('pq_dash_seed');
  localStorage.removeItem('pq_dash_notes');
  seedHex = '';
  notes = [];
  initWasm();
});

$('btn-pq-migrate').addEventListener('click', async () => {
  if (!wasm) return;
  const st = (await api('/status')).json;
  const asset = $('pq-asset').value.trim();
  const amount = BigInt($('pq-amount').value.trim());
  const qrom = $('pq-qrom').value === 'true';
  const t0 = performance.now();
  const proved = JSON.parse(
    wasm.pq_prove_migrate(seedHex, asset, amount, st.anchor_root, BigInt(st.epoch), qrom),
  );
  const proveMs = (performance.now() - t0).toFixed(1);
  const verified = JSON.parse(wasm.pq_verify_tx_standalone(proved.tx_hex, st.anchor_root));
  const sub = await api('/submit_tx', { tx_hex: proved.tx_hex });
  if (sub.ok && sub.json?.ok) {
    notes.push({
      denom: asset,
      amount: Number(amount),
      position: sub.json.first_output_pos,
      note_hex: proved.output_note_hex,
      spent: false,
    });
    renderNotesSummary();
  }
  $('prover-log').textContent = JSON.stringify({ proveMs, verified, submit: sub.json ?? sub.text }, null, 2);
  refreshAll();
});

async function spendOrSwap(isSwap) {
  if (!wasm) return;
  const note = notes.find(n => !n.spent);
  if (!note) {
    $('prover-log').textContent = 'No unspent test note — click "Prove & Submit Migrate Tx" first.';
    return;
  }
  const st = (await api('/status')).json;
  const wit = (await api(`/witness/${note.position}`)).json;
  const qrom = $('pq-qrom').value === 'true';
  const t0 = performance.now();
  const proved = JSON.parse(
    isSwap
      ? wasm.pq_prove_swap(
          seedHex,
          JSON.stringify(note),
          wit.witness_hex,
          'USDC',
          BigInt(note.amount),
          1000n,
          st.anchor_root,
          BigInt(st.epoch),
          qrom,
        )
      : wasm.pq_prove_spend(
          seedHex,
          JSON.stringify(note),
          wit.witness_hex,
          $('pq-addr').value,
          BigInt(Math.max(note.amount - 1000, 1)),
          1000n,
          st.anchor_root,
          BigInt(st.epoch),
          qrom,
        ),
  );
  const proveMs = (performance.now() - t0).toFixed(1);
  const verified = JSON.parse(wasm.pq_verify_tx_standalone(proved.tx_hex, st.anchor_root));
  const sub = await api('/submit_tx', { tx_hex: proved.tx_hex });
  if (sub.ok && sub.json?.ok) {
    note.spent = true;
    renderNotesSummary();
  }
  $('prover-log').textContent = JSON.stringify({ proveMs, verified, submit: sub.json ?? sub.text }, null, 2);
  refreshAll();
}

$('btn-pq-swap').addEventListener('click', () => spendOrSwap(true));
$('btn-pq-spend').addEventListener('click', () => spendOrSwap(false));

// ---- Q-Day Drills & Escrow ----
async function runQday(chain) {
  const r = await api('/escrow/quantum-recovery', {
    chain,
    destination_pq_addr: $('qday-dest').value.trim(),
  });
  $('qday-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
  showBanner(r.ok ? `${chain.toUpperCase()} Q-Day drill verified (${r.json.proof_bytes} B)` : r.text, r.ok ? 'ok' : 'err');
}
$('btn-qday-zec').addEventListener('click', () => runQday('zcash'));
$('btn-qday-btc').addEventListener('click', () => runQday('bitcoin'));

$('btn-frost-dep').addEventListener('click', async () => {
  const randHex = Array.from(crypto.getRandomValues(new Uint8Array(32)))
    .map(b => b.toString(16).padStart(2, '0'))
    .join('');
  const r = await api('/escrow/deposit', {
    chain: $('frost-chain').value,
    l1_txid: randHex,
    amount: Number($('frost-amount').value),
    recipient_pq_addr: $('frost-dest').value.trim(),
  });
  $('frost-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
  refreshAll();
});

$('btn-frost-wd').addEventListener('click', async () => {
  const r = await api('/escrow/withdraw', {
    chain: $('frost-chain').value,
    amount: Number($('frost-amount').value),
    destination_l1_addr: $('frost-dest').value.trim(),
  });
  $('frost-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
  refreshAll();
});

$('btn-room-open').addEventListener('click', async () => {
  const r = await api('/escrow/room/open', {
    chain: 'zcash',
    label: $('room-label').value.trim(),
    pot_amount: Number($('room-pot').value),
  });
  showBanner(r.ok ? `Opened 2-of-3 room` : r.text, r.ok ? 'ok' : 'err');
  refreshAll();
});

$('btn-proxy-rotate').addEventListener('click', async () => {
  const r = await api('/escrow/proxy/rotate', {
    validator_index: Number($('proxy-idx').value),
    operator_label: $('proxy-label').value.trim(),
  });
  $('proxy-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
});

$('btn-proxy-slash').addEventListener('click', async () => {
  const r = await api('/escrow/proxy/slash', {
    validator_index: Number($('proxy-idx').value),
    fault_kind: 'double_sign',
  });
  $('proxy-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
});

// ---- EVM Bridge QA ----
let lastEvmTxHash = null;
$('btn-evm-dep').addEventListener('click', async () => {
  const txHash =
    $('evm-txhash').value.trim() ||
    '0x' +
      Array.from(crypto.getRandomValues(new Uint8Array(32)))
        .map(b => b.toString(16).padStart(2, '0'))
        .join('');
  lastEvmTxHash = txHash;
  const r = await api('/evm/deposit', {
    chain_id: Number($('evm-chain').value),
    asset: $('evm-asset').value.trim(),
    amount_micro: Number($('evm-amount').value),
    tx_hash: txHash,
    recipient_pq_addr: $('pq-addr').value || 'penumbra2_pq_test_recipient',
    verify_live_rpc: $('evm-live-rpc').checked,
  });
  $('evm-dep-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
  refreshAll();
});

$('btn-evm-replay').addEventListener('click', async () => {
  if (!lastEvmTxHash) {
    $('evm-dep-log').textContent = 'Submit an EVM deposit first, then click Replay.';
    return;
  }
  const r = await api('/evm/deposit', {
    chain_id: Number($('evm-chain').value),
    asset: $('evm-asset').value.trim(),
    amount_micro: Number($('evm-amount').value),
    tx_hash: lastEvmTxHash,
    recipient_pq_addr: 'penumbra2_pq_test_recipient',
    verify_live_rpc: false,
  });
  $('evm-dep-log').textContent = `HTTP ${r.status} (expected 400 replay reject):\n${r.text}`;
});

$('btn-evm-wd').addEventListener('click', async () => {
  const r = await api('/evm/withdraw', {
    chain_id: Number($('evm-chain').value),
    asset: $('evm-asset').value.trim(),
    amount_micro: Number($('evm-wd-amt').value),
    recipient_evm_addr: $('evm-wd-dest').value.trim(),
  });
  $('evm-wd-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
  refreshAll();
});

// ---- Sniper Race QA ----
$('btn-sniper-race').addEventListener('click', async () => {
  const tokenId = $('launch-token-select').value;
  if (!tokenId) return;
  const r = await api('/launch/trade', {
    token_id: tokenId,
    trader: 'qa-user',
    is_buy: true,
    amount_in: Number($('launch-buy-amt').value),
    simulate_sniper_race: true,
  });
  $('sniper-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : r.text;
  refreshAll();
});

// ---- Old-Pool Testnet Faucet ----
$('btn-faucet-mint').addEventListener('click', async () => {
  const addr = $('faucet-addr').value.trim();
  if (!addr) {
    showBanner('Paste a penumbra1… address from Zafu first.', 'err');
    return;
  }
  const btn = $('btn-faucet-mint');
  btn.disabled = true;
  $('faucet-log').textContent = 'Submitting faucet mint to next 3s Simplex block…';
  try {
    const r = await api('/faucet', { address: addr });
    $('faucet-log').textContent = r.json ? JSON.stringify(r.json, null, 2) : `HTTP ${r.status}: ${r.text}`;
    if (r.ok && r.json) {
      showBanner(
        `Minted 10,000 UM + 25,000 USDC + 100 opZEC + 2 pBTC at height #${r.json.height}! Open Veil /portfolio to migrate to penumbra-2.`,
        'ok',
      );
      refreshAll();
    } else {
      showBanner(`Faucet failed (HTTP ${r.status}): ${r.text}`, 'err');
    }
  } finally {
    btn.disabled = false;
  }
});

initWasm();
refreshAll();
setInterval(refreshAll, 5000);

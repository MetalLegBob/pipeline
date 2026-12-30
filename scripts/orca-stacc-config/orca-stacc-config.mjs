#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// Zero-dependency dry-run generator for stacc-controlled Orca WhirlpoolsConfig
// instructions and Pipeline strategy-orca registration manifests.
// Attribution: @staccoverflow
//
// Safety invariants:
// - Dry-run only: refuses any flag requesting private keys or live RPC submission.
// - Never signs, reads keypair files, or mutates mainnet state.
// - Uses exact Anchor discriminators and Borsh encodings verified against wp2 and pipeline-strategy-interface.

import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { argv, exit, stdout } from 'node:process';

const BASE58_ALPHABET = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
const BASE58_MAP = new Map([...BASE58_ALPHABET].map((c, i) => [c, i]));

const SYSTEM_PROGRAM_ID = '11111111111111111111111111111111';
const RENT_SYSVAR_ID = 'SysvarRent111111111111111111111111111111111';
const TOKEN_PROGRAM_ID = 'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA';
const ATA_PROGRAM_ID = 'ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL';
const CANONICAL_WHIRLPOOL_PROGRAM_ID = 'whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc';
const DEFAULT_PIPELINE_PROGRAM_ID = 'PiPEf4fFBpYXCtgfiWgVWzZNXnq2wZ7bnXidJCTwf34';
const DEFAULT_STRATEGY_PROGRAM_ID = 'orcaStr111111111111111111111111111111111111';
const MAX_FEE_RATE = 60_000;
const MAX_PROTOCOL_FEE_RATE = 2_500;
const MIN_SQRT_PRICE_X64 = 4_295_048_016n;
const MAX_SQRT_PRICE_X64 = 79_226_673_515_401_279_992_447_579_055n;

// Verified mainnet/devnet ADMINS from wp2/programs/whirlpool/src/auth/admin.rs.
const CANONICAL_ORCA_ADMINS = {
  'mainnet-beta': [
    'GwH3Hiv5mACLX3ufTw1pFsrhSPon5tdw252DBs4Rx4PV',
    'AqiJTdr9jLPDAk5prGhWFHtSM1qJszAsdZVV7oeinxhh',
  ],
  devnet: [
    '3otH3AHWqkqgSVfKFkrxyDqd2vK6LcaqigHrFEmWcGuo',
    '9Pxdxw2iC1FY5qG3wsRLU6tDjstzEUvTEpPoFQeXZYMy',
  ],
  localnet: [
    'tstYmkF9JHjZbSugJe1H3ygUTox1bqSxpn5QjxMwVrm',
    'tstxHWKz4c1ChCqTcqvTMfcrxKQCs4ka1ypdTuZu5pH',
  ],
};

function sha256(buf) {
  return createHash('sha256').update(buf).digest();
}

function anchorDisc(name) {
  return sha256(Buffer.from(name, 'utf8')).subarray(0, 8);
}

function b58Decode(str) {
  if (typeof str !== 'string' || str.length === 0) {
    throw new Error(`Invalid base58 pubkey: ${str}`);
  }
  const bytes = [];
  for (const ch of str) {
    const val = BASE58_MAP.get(ch);
    if (val === undefined) throw new Error(`Invalid base58 char '${ch}' in ${str}`);
    let carry = val;
    for (let i = 0; i < bytes.length; i++) {
      carry += bytes[i] * 58;
      bytes[i] = carry & 0xff;
      carry >>= 8;
    }
    while (carry > 0) {
      bytes.push(carry & 0xff);
      carry >>= 8;
    }
  }
  for (const ch of str) {
    if (ch === '1') bytes.push(0);
    else break;
  }
  const out = Buffer.from(bytes.reverse());
  if (out.length !== 32) {
    throw new Error(`Expected 32-byte pubkey, got ${out.length} bytes for ${str}`);
  }
  return out;
}

function b58Encode(buf) {
  let digits = [0];
  for (const byte of buf) {
    let carry = byte;
    for (let i = 0; i < digits.length; i++) {
      carry += digits[i] << 8;
      digits[i] = carry % 58;
      carry = Math.floor(carry / 58);
    }
    while (carry > 0) {
      digits.push(carry % 58);
      carry = Math.floor(carry / 58);
    }
  }
  let out = '';
  for (const byte of buf) {
    if (byte === 0) out += '1';
    else break;
  }
  for (let i = digits.length - 1; i >= 0; i--) {
    out += BASE58_ALPHABET[digits[i]];
  }
  return out;
}

// Ed25519 field prime p = 2^255 - 19 for exact isOnCurve check during PDA derivation.
const ED_P = (1n << 255n) - 19n;
const ED_D = (-121665n * modPow(121666n, ED_P - 2n, ED_P) % ED_P + ED_P) % ED_P;

function modPow(base, exp, mod) {
  let result = 1n;
  let b = ((base % mod) + mod) % mod;
  let e = exp;
  while (e > 0n) {
    if (e & 1n) result = (result * b) % mod;
    e >>= 1n;
    b = (b * b) % mod;
  }
  return result;
}

function isOnCurve(bytes32) {
  // Check whether bytes32 is a canonical compressed Ed25519 point (Solana PDA rule).
  let y = 0n;
  for (let i = 31; i >= 0; i--) {
    const b = i === 31 ? bytes32[i] & 0x7f : bytes32[i];
    y = (y << 8n) | BigInt(b);
  }
  if (y >= ED_P) return false;
  const y2 = (y * y) % ED_P;
  const u = (y2 - 1n + ED_P) % ED_P;
  const v = ((ED_D * y2) % ED_P + 1n) % ED_P;
  const invV = modPow(v, ED_P - 2n, ED_P);
  const x2 = (u * invV) % ED_P;
  if (x2 === 0n) return true;
  // Legendre symbol: x2 is a quadratic residue mod p iff x2^((p-1)/2) == 1 mod p.
  return modPow(x2, (ED_P - 1n) >> 1n, ED_P) === 1n;
}

function findProgramAddress(seeds, programIdBytes) {
  const marker = Buffer.from('ProgramDerivedAddress', 'utf8');
  for (let bump = 255; bump >= 0; bump--) {
    const h = createHash('sha256');
    for (const seed of seeds) h.update(seed);
    h.update(Buffer.from([bump]));
    h.update(programIdBytes);
    h.update(marker);
    const digest = h.digest();
    if (!isOnCurve(digest)) {
      return { address: b58Encode(digest), bytes: digest, bump };
    }
  }
  throw new Error('Could not find off-curve PDA');
}

function u16le(n) {
  const b = Buffer.alloc(2);
  b.writeUInt16LE(n, 0);
  return b;
}

function u32le(n) {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n, 0);
  return b;
}

function u128le(nBig) {
  const b = Buffer.alloc(16);
  let x = BigInt(nBig);
  for (let i = 0; i < 16; i++) {
    b[i] = Number(x & 0xffn);
    x >>= 8n;
  }
  return b;
}

function borshOptionPubkey(maybePubkey) {
  if (!maybePubkey) return Buffer.from([0]);
  return Buffer.concat([Buffer.from([1]), b58Decode(maybePubkey)]);
}

function compareMints(a, b) {
  const ba = b58Decode(a);
  const bb = b58Decode(b);
  return Buffer.compare(ba, bb);
}

function encodePolicy(policy) {
  return Buffer.concat([
    b58Decode(policy.expected_config),
    b58Decode(policy.expected_whirlpool_program),
    borshOptionPubkey(policy.expected_fee_authority),
    borshOptionPubkey(policy.expected_protocol_fee_authority),
    borshOptionPubkey(policy.expected_reward_super_authority),
    borshOptionPubkey(policy.expected_reward_authority),
    u16le(policy.min_tick_spacing),
    u16le(policy.max_tick_spacing),
    u16le(policy.max_fee_rate),
    u16le(policy.max_protocol_fee_rate),
    borshOptionPubkey(policy.access_guard),
  ]);
}

function encodeInitParams(modeByte, policy) {
  return Buffer.concat([Buffer.from([modeByte]), encodePolicy(policy)]);
}

function buildMeta(pubkey, writable, signer) {
  return { pubkey, writable, signer };
}

function buildIx(label, programId, accounts, dataBuf) {
  return {
    label,
    program_id: programId,
    accounts,
    data_hex: dataBuf.toString('hex'),
    data_base64: dataBuf.toString('base64'),
  };
}

function validateConfig(cfg) {
  const errors = [];
  if (cfg.schema !== 'orca-stacc-config/1') errors.push('schema must be orca-stacc-config/1');
  if (!['mainnet-beta', 'devnet', 'localnet'].includes(cfg.cluster)) {
    errors.push(`Invalid cluster: ${cfg.cluster}`);
  }
  for (const field of ['whirlpool_program_id', 'pipeline_program_id', 'strategy_program_id']) {
    try { b58Decode(cfg[field]); } catch (e) { errors.push(`${field}: ${e.message}`); }
  }
  if (!cfg.config) errors.push('Missing config object');
  else {
    const pfr = cfg.config.default_protocol_fee_rate;
    if (!Number.isInteger(pfr) || pfr < 0 || pfr > MAX_PROTOCOL_FEE_RATE) {
      errors.push(`default_protocol_fee_rate ${pfr} out of bounds [0, ${MAX_PROTOCOL_FEE_RATE}]`);
    }
    for (const k of ['address', 'fee_authority', 'collect_protocol_fees_authority', 'reward_emissions_super_authority']) {
      try { b58Decode(cfg.config[k]); } catch (e) { errors.push(`config.${k}: ${e.message}`); }
    }
  }
  if (!Array.isArray(cfg.fee_tiers) || cfg.fee_tiers.length === 0) {
    errors.push('fee_tiers must be a non-empty array');
  } else {
    for (const ft of cfg.fee_tiers) {
      if (!Number.isInteger(ft.tick_spacing) || ft.tick_spacing < 1 || ft.tick_spacing > 32768) {
        errors.push(`Invalid tick_spacing ${ft.tick_spacing}`);
      }
      if (!Number.isInteger(ft.default_fee_rate) || ft.default_fee_rate < 0 || ft.default_fee_rate > MAX_FEE_RATE) {
        errors.push(`Invalid default_fee_rate ${ft.default_fee_rate}`);
      }
    }
  }
  if (!Array.isArray(cfg.pools) || cfg.pools.length === 0) {
    errors.push('pools must be a non-empty array');
  } else {
    for (const pool of cfg.pools) {
      if (!['canonical', 'pinned-config'].includes(pool.adapter_mode)) {
        errors.push(`pool ${pool.name}: invalid adapter_mode ${pool.adapter_mode}`);
      }
      if (pool.adapter_mode === 'canonical' && pool.whirlpool_program_id !== CANONICAL_WHIRLPOOL_PROGRAM_ID) {
        errors.push(`pool ${pool.name}: canonical mode requires ${CANONICAL_WHIRLPOOL_PROGRAM_ID}`);
      }
      if (compareMints(pool.mint_a, pool.mint_b) >= 0) {
        errors.push(`pool ${pool.name}: token_mint_a must be strictly less than token_mint_b lexicographically`);
      }
      const sp = BigInt(pool.initial_sqrt_price_x64);
      if (sp < MIN_SQRT_PRICE_X64 || sp > MAX_SQRT_PRICE_X64) {
        errors.push(`pool ${pool.name}: initial_sqrt_price_x64 out of bounds`);
      }
      if (pool.max_fee_rate !== undefined && pool.max_fee_rate > MAX_FEE_RATE) {
        errors.push(`pool ${pool.name}: max_fee_rate > ${MAX_FEE_RATE}`);
      }
      if (pool.max_protocol_fee_rate !== undefined && pool.max_protocol_fee_rate > MAX_PROTOCOL_FEE_RATE) {
        errors.push(`pool ${pool.name}: max_protocol_fee_rate > ${MAX_PROTOCOL_FEE_RATE}`);
      }
    }
  }
  if (errors.length > 0) {
    throw new Error(`Config validation failed:\n- ${errors.join('\n- ')}`);
  }
}

function generateManifest(cfg) {
  validateConfig(cfg);
  const wpProgBytes = b58Decode(cfg.whirlpool_program_id);
  const pipelineProgBytes = b58Decode(cfg.pipeline_program_id);
  const strategyProgBytes = b58Decode(cfg.strategy_program_id);
  const ataProgBytes = b58Decode(ATA_PROGRAM_ID);
  const funder = cfg.funder ?? SYSTEM_PROGRAM_ID;
  const cfgBytes = b58Decode(cfg.config.address);

  const instructions = [];
  const warnings = [];

  if (cfg.config.mode === 'canonical-admin-delegated') {
    warnings.push(
      `Canonical Orca program (${CANONICAL_WHIRLPOOL_PROGRAM_ID}) restricts initialize_config to ADMINS: ${CANONICAL_ORCA_ADMINS[cfg.cluster].join(', ')}. Delegate config authorities to stacc during initialize_config, or deploy a custom Whirlpool-layout program ID.`,
    );
  }

  // 1. initialize_config
  instructions.push(
    buildIx(
      'orca:initialize_config',
      cfg.whirlpool_program_id,
      [
        buildMeta(cfg.config.address, true, true),
        buildMeta(funder, true, true),
        buildMeta(SYSTEM_PROGRAM_ID, false, false),
      ],
      Buffer.concat([
        anchorDisc('global:initialize_config'),
        b58Decode(cfg.config.fee_authority),
        b58Decode(cfg.config.collect_protocol_fees_authority),
        b58Decode(cfg.config.reward_emissions_super_authority),
        u16le(cfg.config.default_protocol_fee_rate),
      ]),
    ),
  );

  // 2. initialize_config_extension (optional)
  if (cfg.config.enable_config_extension) {
    const extPda = findProgramAddress([Buffer.from('config_extension'), cfgBytes], wpProgBytes);
    instructions.push(
      buildIx(
        'orca:initialize_config_extension',
        cfg.whirlpool_program_id,
        [
          buildMeta(cfg.config.address, false, false),
          buildMeta(extPda.address, true, false),
          buildMeta(funder, true, true),
          buildMeta(cfg.config.fee_authority, false, true),
          buildMeta(SYSTEM_PROGRAM_ID, false, false),
        ],
        anchorDisc('global:initialize_config_extension'),
      ),
    );
  }

  // 3. initialize_fee_tier
  for (const ft of cfg.fee_tiers) {
    const tsBytes = u16le(ft.tick_spacing);
    const ftPda = findProgramAddress([Buffer.from('fee_tier'), cfgBytes, tsBytes], wpProgBytes);
    instructions.push(
      buildIx(
        `orca:initialize_fee_tier:ts${ft.tick_spacing}`,
        cfg.whirlpool_program_id,
        [
          buildMeta(cfg.config.address, false, false),
          buildMeta(ftPda.address, true, false),
          buildMeta(funder, true, true),
          buildMeta(cfg.config.fee_authority, false, true),
          buildMeta(SYSTEM_PROGRAM_ID, false, false),
        ],
        Buffer.concat([
          anchorDisc('global:initialize_fee_tier'),
          tsBytes,
          u16le(ft.default_fee_rate),
        ]),
      ),
    );
  }

  // 4. initialize_token_badge (optional)
  for (const mint of cfg.token_badges ?? []) {
    const badgePda = findProgramAddress([Buffer.from('token_badge'), cfgBytes, b58Decode(mint)], wpProgBytes);
    const extPda = findProgramAddress([Buffer.from('config_extension'), cfgBytes], wpProgBytes);
    instructions.push(
      buildIx(
        `orca:initialize_token_badge:${mint}`,
        cfg.whirlpool_program_id,
        [
          buildMeta(cfg.config.address, false, false),
          buildMeta(extPda.address, false, false),
          buildMeta(cfg.config.token_badge_authority ?? cfg.config.fee_authority, false, true),
          buildMeta(mint, false, false),
          buildMeta(badgePda.address, true, false),
          buildMeta(funder, true, true),
          buildMeta(SYSTEM_PROGRAM_ID, false, false),
        ],
        anchorDisc('global:initialize_token_badge'),
      ),
    );
  }

  // 5. Pool deployment + Pipeline registration manifests
  const poolManifests = [];
  for (const pool of cfg.pools) {
    const poolProgBytes = b58Decode(pool.whirlpool_program_id);
    const poolCfgBytes = b58Decode(pool.whirlpools_config);
    const mintABytes = b58Decode(pool.mint_a);
    const mintBBytes = b58Decode(pool.mint_b);
    const tsBytes = u16le(pool.tick_spacing);

    const derivedPool = findProgramAddress(
      [Buffer.from('whirlpool'), poolCfgBytes, mintABytes, mintBBytes, tsBytes],
      poolProgBytes,
    );
    const whirlpoolAddress = pool.whirlpool_address ?? derivedPool.address;
    const whirlpoolBytes = b58Decode(whirlpoolAddress);

    const isPinned = pool.adapter_mode === 'pinned-config';
    const modeByte = isPinned ? 1 : 0;
    const policy = {
      expected_config: isPinned ? pool.whirlpools_config : SYSTEM_PROGRAM_ID,
      expected_whirlpool_program: pool.whirlpool_program_id,
      expected_fee_authority: isPinned ? cfg.config.fee_authority : null,
      expected_protocol_fee_authority: isPinned ? cfg.config.collect_protocol_fees_authority : null,
      expected_reward_super_authority: isPinned ? cfg.config.reward_emissions_super_authority : null,
      expected_reward_authority: pool.expected_reward_authority ?? null,
      min_tick_spacing: pool.min_tick_spacing ?? 1,
      max_tick_spacing: pool.max_tick_spacing ?? 32768,
      max_fee_rate: pool.max_fee_rate ?? MAX_FEE_RATE,
      max_protocol_fee_rate: pool.max_protocol_fee_rate ?? MAX_PROTOCOL_FEE_RATE,
      access_guard: pool.access_guard ?? null,
    };

    const policyBytes = encodePolicy(policy);
    const policyDigest = sha256(policyBytes);
    const initData = encodeInitParams(modeByte, policy);

    const marketStatePda = findProgramAddress(
      [Buffer.from('orca-market'), whirlpoolBytes, Buffer.from([modeByte]), policyDigest],
      strategyProgBytes,
    );
    const marketPda = findProgramAddress(
      [Buffer.from('market'), strategyProgBytes, marketStatePda.bytes],
      pipelineProgBytes,
    );
    const feeAuthorityPda = findProgramAddress(
      [Buffer.from('fees'), marketPda.bytes],
      pipelineProgBytes,
    );
    const adapterVaultA = findProgramAddress(
      [marketStatePda.bytes, b58Decode(pool.token_program_a), mintABytes],
      ataProgBytes,
    );
    const adapterVaultB = findProgramAddress(
      [marketStatePda.bytes, b58Decode(pool.token_program_b), mintBBytes],
      ataProgBytes,
    );
    const oraclePda = findProgramAddress([Buffer.from('oracle'), whirlpoolBytes], poolProgBytes);

    if (isPinned) {
      const feeTierPda = findProgramAddress([Buffer.from('fee_tier'), poolCfgBytes, tsBytes], poolProgBytes);
      const badgeA = findProgramAddress([Buffer.from('token_badge'), poolCfgBytes, mintABytes], poolProgBytes);
      const badgeB = findProgramAddress([Buffer.from('token_badge'), poolCfgBytes, mintBBytes], poolProgBytes);
      instructions.push(
        buildIx(
          `orca:initialize_pool_v2:${pool.name}`,
          pool.whirlpool_program_id,
          [
            buildMeta(pool.whirlpools_config, false, false),
            buildMeta(pool.mint_a, false, false),
            buildMeta(pool.mint_b, false, false),
            buildMeta(badgeA.address, false, false),
            buildMeta(badgeB.address, false, false),
            buildMeta(funder, true, true),
            buildMeta(derivedPool.address, true, false),
            buildMeta('<FRESH_VAULT_A_SIGNER>', true, true),
            buildMeta('<FRESH_VAULT_B_SIGNER>', true, true),
            buildMeta(feeTierPda.address, false, false),
            buildMeta(pool.token_program_a, false, false),
            buildMeta(pool.token_program_b, false, false),
            buildMeta(SYSTEM_PROGRAM_ID, false, false),
            buildMeta(RENT_SYSVAR_ID, false, false),
          ],
          Buffer.concat([
            anchorDisc('global:initialize_pool_v2'),
            tsBytes,
            u128le(pool.initial_sqrt_price_x64),
          ]),
        ),
      );
      if (pool.override_fee_rate !== undefined) {
        instructions.push(
          buildIx(
            `orca:set_fee_rate:${pool.name}`,
            pool.whirlpool_program_id,
            [
              buildMeta(pool.whirlpools_config, false, false),
              buildMeta(whirlpoolAddress, true, false),
              buildMeta(cfg.config.fee_authority, false, true),
            ],
            Buffer.concat([anchorDisc('global:set_fee_rate'), u16le(pool.override_fee_rate)]),
          ),
        );
      }
      if (pool.expected_reward_authority) {
        instructions.push(
          buildIx(
            `orca:set_reward_authority_by_super_authority:${pool.name}`,
            pool.whirlpool_program_id,
            [
              buildMeta(pool.whirlpools_config, false, false),
              buildMeta(whirlpoolAddress, true, false),
              buildMeta(cfg.config.reward_emissions_super_authority, false, true),
              buildMeta(pool.expected_reward_authority, false, false),
            ],
            Buffer.concat([
              anchorDisc('global:set_reward_authority_by_super_authority'),
              Buffer.from([0]),
            ]),
          ),
        );
      }
    }

    const createMarketArgs = Buffer.concat([
      anchorDisc('global:create_market'),
      u32le(initData.length),
      initData,
    ]);

    const setupAccounts = [
      buildMeta(whirlpoolAddress, false, false),
      buildMeta(pool.whirlpool_program_id, false, false),
      buildMeta(pool.mint_a, false, false),
      buildMeta(pool.mint_b, false, false),
      buildMeta(adapterVaultA.address, true, false),
      buildMeta(adapterVaultB.address, true, false),
      buildMeta(pool.token_program_a, false, false),
      buildMeta(pool.token_program_b, false, false),
      buildMeta(ATA_PROGRAM_ID, false, false),
    ];
    if (isPinned) {
      setupAccounts.push(buildMeta(pool.whirlpools_config, false, false));
    }

    poolManifests.push({
      name: pool.name,
      adapter_mode: pool.adapter_mode,
      whirlpool: whirlpoolAddress,
      oracle: oraclePda.address,
      market_state: marketStatePda.address,
      market_state_bump: marketStatePda.bump,
      pipeline_market: marketPda.address,
      pipeline_fee_authority: feeAuthorityPda.address,
      adapter_vault_a: adapterVaultA.address,
      adapter_vault_b: adapterVaultB.address,
      policy_digest_hex: policyDigest.toString('hex'),
      init_data_hex: initData.toString('hex'),
      pipeline_create_market_preview: {
        program_id: cfg.pipeline_program_id,
        discriminator_hex: anchorDisc('global:create_market').toString('hex'),
        init_data_len: initData.length,
        data_hex_without_max_lamports: createMarketArgs.toString('hex'),
        note: 'Append max_creator_lamports (u64 LE) and Pipeline fixed create_market accounts via pipeline-client.',
        strategy_setup_accounts: setupAccounts,
      },
      pipeline_init_fee_accounts: [
        { mint: pool.mint_a, token_program: pool.token_program_a, fee_authority: feeAuthorityPda.address },
        { mint: pool.mint_b, token_program: pool.token_program_b, fee_authority: feeAuthorityPda.address },
      ],
    });
  }

  return {
    schema: 'orca-stacc-manifest/1',
    dry_run: true,
    network_mutations_performed: false,
    generated_by: '@staccoverflow',
    cluster: cfg.cluster,
    whirlpool_program_id: cfg.whirlpool_program_id,
    pipeline_program_id: cfg.pipeline_program_id,
    strategy_program_id: cfg.strategy_program_id,
    warnings,
    instructions,
    pools: poolManifests,
  };
}

function runSelfTest() {
  const wpProgBytes = b58Decode(CANONICAL_WHIRLPOOL_PROGRAM_ID);
  const pool = b58Decode('HJPjoWUrhoZzkNfRpHuieeFk9WcZWjwy6PBjZ81ngndJ');
  const ta = findProgramAddress(
    [Buffer.from('tick_array'), pool, Buffer.from('-11264', 'utf8')],
    wpProgBytes,
  );
  if (ta.address !== '81T5kNuPRkyVzhwbe2RpKR7wmQpGJ7RBkGPdTqyfa5vq') {
    throw new Error(`PDA mismatch: got ${ta.address}`);
  }
  const discSwapV2 = anchorDisc('global:swap_v2').toString('hex');
  if (discSwapV2 !== '2b04ed0b1ac91e62') {
    throw new Error(`swap_v2 discriminator mismatch: ${discSwapV2}`);
  }
  const discInitCfg = anchorDisc('global:initialize_config').toString('hex');
  if (discInitCfg !== 'd07f1501c2bec446') {
    throw new Error(`initialize_config discriminator mismatch: ${discInitCfg}`);
  }
  const sample = JSON.parse(readFileSync(new URL('./config.example.json', import.meta.url), 'utf8'));
  const manifest = generateManifest(sample);
  if (manifest.dry_run !== true || manifest.pools.length !== 2 || manifest.instructions.length < 5) {
    throw new Error('Unexpected manifest shape in self-test');
  }
  stdout.write(JSON.stringify({ ok: true, tick_array_pda: ta.address, pools: manifest.pools.length, instructions: manifest.instructions.length }, null, 2) + '\n');
}

function generateFromInventory(inv, opts = {}) {
  if (!inv || !Array.isArray(inv.configs) || typeof inv.program !== 'string') {
    throw new Error('Invalid inventory.json shape: expected { program, authority, configs[] }');
  }
  const wpProgramId = inv.program;
  const pipelineProgramId = opts.pipelineProgramId ?? DEFAULT_PIPELINE_PROGRAM_ID;
  const strategyProgramId = opts.strategyProgramId ?? DEFAULT_STRATEGY_PROGRAM_ID;
  const maxProtocolFeeRate = opts.maxProtocolFeeRate ?? 1;
  const activeOnly = Boolean(opts.activeOnly);
  if (!Number.isInteger(maxProtocolFeeRate) || maxProtocolFeeRate < 0 || maxProtocolFeeRate > MAX_PROTOCOL_FEE_RATE) {
    throw new Error(`Invalid --max-protocol-fee-rate ${maxProtocolFeeRate}`);
  }

  const wpProgBytes = b58Decode(wpProgramId);
  const pipelineProgBytes = b58Decode(pipelineProgramId);
  const strategyProgBytes = b58Decode(strategyProgramId);
  const ataProgBytes = b58Decode(ATA_PROGRAM_ID);
  const tokenProgBytes = b58Decode(TOKEN_PROGRAM_ID);

  let configsWithNoPools = 0;
  let totalPools = 0;
  let poolsWithLiquidity = 0;
  const standardPools = [];
  const skippedAdaptivePools = [];
  const skippedZeroLiquidity = [];
  const configSummaries = [];

  for (const cfg of inv.configs) {
    const cfgAddress = cfg.address;
    const cfgBytes = b58Decode(cfgAddress);
    const pools = Array.isArray(cfg.pools) ? cfg.pools : [];
    if (pools.length === 0) configsWithNoPools++;
    configSummaries.push({
      address: cfgAddress,
      fee_authority: cfg.feeAuthority,
      collect_protocol_fees_authority: cfg.collectProtocolFeesAuthority,
      reward_emissions_super_authority: cfg.rewardEmissionsSuperAuthority,
      roles: cfg.roles ?? [],
      pool_count: pools.length,
      fee_tiers: cfg.feeTiers ?? 0,
      adaptive_fee_tiers: cfg.adaptiveFeeTiers ?? 0,
      config_extensions: cfg.configExtensions ?? 0,
      default_protocol_fee_rate_snapshot: cfg.defaultProtocolFeeRate,
      target_protocol_fee_rate: maxProtocolFeeRate,
    });

    for (const pool of pools) {
      totalPools++;
      const hasLiq = BigInt(pool.liquidity ?? '0') > 0n;
      if (hasLiq) poolsWithLiquidity++;
      if (activeOnly && !hasLiq) {
        skippedZeroLiquidity.push(pool.address);
        continue;
      }
      const tickSpacing = Number(pool.tickSpacing);
      const feeTierIndexSeed = Number(pool.feeTierIndexSeed ?? tickSpacing);
      if (feeTierIndexSeed !== tickSpacing) {
        skippedAdaptivePools.push({
          address: pool.address,
          whirlpools_config: cfgAddress,
          tick_spacing: tickSpacing,
          fee_tier_index_seed: feeTierIndexSeed,
          reason: 'adaptive-fee pool (rejected by strategy-orca until volatility accumulator is mirrored)',
        });
        continue;
      }
      if (compareMints(pool.tokenMintA, pool.tokenMintB) >= 0) {
        throw new Error(`Invalid mint order in pool ${pool.address}`);
      }

      const poolBytes = b58Decode(pool.address);
      const mintABytes = b58Decode(pool.tokenMintA);
      const mintBBytes = b58Decode(pool.tokenMintB);
      const policy = {
        expected_config: cfgAddress,
        expected_whirlpool_program: wpProgramId,
        expected_fee_authority: cfg.feeAuthority === inv.authority ? cfg.feeAuthority : null,
        expected_protocol_fee_authority:
          cfg.collectProtocolFeesAuthority === inv.authority
            ? cfg.collectProtocolFeesAuthority
            : null,
        expected_reward_super_authority:
          cfg.rewardEmissionsSuperAuthority === inv.authority
            ? cfg.rewardEmissionsSuperAuthority
            : null,
        expected_reward_authority: null,
        min_tick_spacing: tickSpacing,
        max_tick_spacing: tickSpacing,
        max_fee_rate: MAX_FEE_RATE,
        max_protocol_fee_rate: maxProtocolFeeRate,
        access_guard: null,
      };
      const policyDigest = sha256(encodePolicy(policy));
      const initData = encodeInitParams(1, policy);
      const marketStatePda = findProgramAddress(
        [Buffer.from('orca-market'), poolBytes, Buffer.from([1]), policyDigest],
        strategyProgBytes,
      );
      const marketPda = findProgramAddress(
        [Buffer.from('market'), strategyProgBytes, marketStatePda.bytes],
        pipelineProgBytes,
      );
      const feeAuthorityPda = findProgramAddress(
        [Buffer.from('fees'), marketPda.bytes],
        pipelineProgBytes,
      );
      const oraclePda = findProgramAddress([Buffer.from('oracle'), poolBytes], wpProgBytes);
      const adapterVaultA = findProgramAddress(
        [marketStatePda.bytes, tokenProgBytes, mintABytes],
        ataProgBytes,
      );
      const adapterVaultB = findProgramAddress(
        [marketStatePda.bytes, tokenProgBytes, mintBBytes],
        ataProgBytes,
      );

      standardPools.push({
        whirlpool: pool.address,
        whirlpools_config: cfgAddress,
        adapter_mode: 'pinned-config',
        mint_a: pool.tokenMintA,
        mint_b: pool.tokenMintB,
        tick_spacing: tickSpacing,
        fee_rate_snapshot: pool.feeRate,
        protocol_fee_rate_snapshot: pool.protocolFeeRate,
        has_liquidity_snapshot: hasLiq,
        oracle: oraclePda.address,
        market_state: marketStatePda.address,
        market_state_bump: marketStatePda.bump,
        pipeline_market: marketPda.address,
        pipeline_fee_authority: feeAuthorityPda.address,
        adapter_vault_a_spl_default: adapterVaultA.address,
        adapter_vault_b_spl_default: adapterVaultB.address,
        policy_digest_hex: policyDigest.toString('hex'),
        init_data_hex: initData.toString('hex'),
        token_program_note:
          'Confirm live mint owner (SPL Token vs Token-2022) before submitting create_market; recompute ATA if Token-2022.',
      });
    }
  }

  return {
    schema: 'orca-stacc-inventory-manifest/1',
    dry_run: true,
    network_mutations_performed: false,
    generated_by: '@staccoverflow',
    authority: inv.authority,
    whirlpool_program_id: wpProgramId,
    pipeline_program_id: pipelineProgramId,
    strategy_program_id: strategyProgramId,
    target_max_protocol_fee_rate_bps_of_lp_fee: maxProtocolFeeRate,
    inventory_generated_at: inv.generatedAt ?? null,
    summary: {
      total_configs: inv.configs.length,
      configs_with_no_pools: configsWithNoPools,
      total_pools_in_inventory: totalPools,
      pools_with_liquidity_snapshot: poolsWithLiquidity,
      standard_pools_manifested: standardPools.length,
      skipped_adaptive_fee_pools: skippedAdaptivePools.length,
      skipped_zero_liquidity_pools: skippedZeroLiquidity.length,
    },
    configs: configSummaries,
    pools: standardPools,
    skipped_adaptive_fee: skippedAdaptivePools,
  };
}

function main() {
  const args = argv.slice(2);
  if (args.includes('--execute') || args.includes('--send') || args.includes('--keypair')) {
    throw new Error('Refusing live execution or keypair access: this helper is strictly dry-run only.');
  }
  if (args.includes('--self-test')) {
    runSelfTest();
    return;
  }
  let configPath = null;
  let inventoryPath = null;
  let outPath = null;
  let activeOnly = false;
  let maxProtocolFeeRate = 1;
  let strategyProgramId = DEFAULT_STRATEGY_PROGRAM_ID;
  let pipelineProgramId = DEFAULT_PIPELINE_PROGRAM_ID;
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--config' && args[i + 1]) configPath = args[++i];
    else if (args[i] === '--inventory' && args[i + 1]) inventoryPath = args[++i];
    else if (args[i] === '--out' && args[i + 1]) outPath = args[++i];
    else if (args[i] === '--active-only') activeOnly = true;
    else if (args[i] === '--max-protocol-fee-rate' && args[i + 1]) {
      maxProtocolFeeRate = Number(args[++i]);
    } else if (args[i] === '--strategy-program' && args[i + 1]) {
      strategyProgramId = args[++i];
    } else if (args[i] === '--pipeline-program' && args[i + 1]) {
      pipelineProgramId = args[++i];
    } else if (args[i] === '--help' || args[i] === '-h') {
      stdout.write(
        'Usage:\n' +
          '  node orca-stacc-config.mjs --config <file.json> [--out <manifest.json>]\n' +
          '  node orca-stacc-config.mjs --inventory <inventory.json> [--active-only] [--max-protocol-fee-rate 1] [--out <manifest.json>]\n' +
          '  node orca-stacc-config.mjs --self-test\n',
      );
      return;
    }
  }
  if (configPath && inventoryPath) {
    throw new Error('Pass either --config or --inventory, not both.');
  }
  let manifest;
  if (inventoryPath) {
    const inv = JSON.parse(readFileSync(inventoryPath, 'utf8'));
    manifest = generateFromInventory(inv, {
      activeOnly,
      maxProtocolFeeRate,
      strategyProgramId,
      pipelineProgramId,
    });
  } else if (configPath) {
    const cfg = JSON.parse(readFileSync(configPath, 'utf8'));
    manifest = generateManifest(cfg);
  } else {
    throw new Error('Missing --config <file.json> or --inventory <inventory.json> (or pass --self-test)');
  }
  const text = JSON.stringify(manifest, null, 2) + '\n';
  if (outPath) writeFileSync(outPath, text, 'utf8');
  else stdout.write(text);
}

try {
  main();
} catch (err) {
  console.error(err instanceof Error ? err.message : String(err));
  exit(1);
}

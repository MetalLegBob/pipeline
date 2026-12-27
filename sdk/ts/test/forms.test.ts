// Building instructions from metadata `init` and `seed`, checked against addresses derived
// independently, modelled on the constant-product test strategy.

import {
    AccountRole,
    getAddressEncoder,
    getProgramDerivedAddress,
    type Address,
    type GetAccountInfoApi,
    type Rpc,
} from '@solana/kit';
import { describe, expect, it } from 'vitest';

import {
    anchorDiscriminator,
    associatedTokenAddress,
    buildCreateMarketFromMetadata,
    buildSeedData,
    createMarket,
    encodeArg,
    encodeArgs,
    marketPda,
    MetadataInstructionError,
    resolveAccountSource,
    resolveInit,
    resolveMetadataAccountList,
    resolveMetadataAccounts,
    decodeSeedData,
    resolveSeedAccounts,
    STRATEGY_DISCRIMINATORS,
    SYSTEM_PROGRAM_ADDRESS,
    ASSOCIATED_TOKEN_PROGRAM_ADDRESS,
    TOKEN_2022_PROGRAM_ADDRESS,
    TOKEN_PROGRAM_ADDRESS,
    type MarketView,
    type MetadataAccount,
    type MetadataInit,
    type MetadataSeed,
} from '../src/index.js';
import { hex, key } from './helpers.js';
import { sampleMetadata } from './metadata-sample.js';

const strategyProgram = key(7);
const wallet = key(30);
const mintA = key(13);
const mintB = key(14);

async function market(): Promise<MarketView> {
    return {
        market: await marketPda(strategyProgram, key(8)),
        strategyProgram,
        marketState: key(8),
        mints: [mintA, mintB],
        vaults: [key(16), key(17)],
        tokenPrograms: [TOKEN_PROGRAM_ADDRESS, TOKEN_2022_PROGRAM_ADDRESS],
        supportsExactOut: true,
    };
}

const bytes = (address: Address) => getAddressEncoder().encode(address) as Uint8Array;

describe('encodeArg', () => {
    it('Borsh-encodes every type', () => {
        expect(hex(encodeArg('u8', 255))).toBe('ff');
        expect(hex(encodeArg('u16', '258'))).toBe('0201');
        expect(hex(encodeArg('u32', 1n))).toBe('01000000');
        expect(hex(encodeArg('u64', '18446744073709551615'))).toBe('ffffffffffffffff');
        expect(hex(encodeArg('i64', -1))).toBe('ffffffffffffffff');
        expect(hex(encodeArg('bool', 'true'))).toBe('01');
        expect(hex(encodeArg('pubkey', key(1)))).toBe('01'.repeat(32));
        expect(hex(encodeArg('bytes', '0xabcd'))).toBe('02000000abcd');
        expect(hex(encodeArg('bytes', new Uint8Array([1])))).toBe('0100000001');
        expect(hex(encodeArg('string', 'hi'))).toBe('020000006869');
    });

    it('rejects out-of-range and mistyped values', () => {
        expect(() => encodeArg('u8', 256)).toThrow(MetadataInstructionError);
        expect(() => encodeArg('u64', -1n)).toThrow(/out of range/);
        expect(() => encodeArg('u64', 1.5)).toThrow(/integer/);
        expect(() => encodeArg('bool', 1)).toThrow(/boolean/);
        expect(() => encodeArg('pubkey', 'nope')).toThrow(/address/);
        expect(() => encodeArg('bytes', 'xyz')).toThrow(/bytes/);
    });
});

describe('anchorDiscriminator', () => {
    it('matches the strategy interface and the guide example', async () => {
        expect(await anchorDiscriminator('pipeline_init_market')).toEqual(STRATEGY_DISCRIMINATORS.initMarket);
        expect(hex(await anchorDiscriminator('deposit'))).toBe('f223c68952e1f2b6');
    });
});

describe('account sources', () => {
    it('resolves an existing market’s accounts and the wallet’s token accounts', async () => {
        const accounts: MetadataAccount[] = [
            { name: 'depositor', source: 'wallet', signer: true },
            { name: 'pool', source: 'market_state', writable: true },
            { name: 'depositor_a', source: 'wallet_token_account:0', writable: true },
            { name: 'depositor_b', source: 'wallet_token_account:1', writable: true },
            { name: 'vault_a', source: 'vault:0', writable: true },
            { name: 'vault_b', source: 'vault:1', writable: true },
            { name: 'mint_a', source: 'mint:0' },
            { name: 'mint_b', source: 'mint:1' },
            { name: 'token_program_a', source: 'token_program:0' },
            { name: 'token_program_b', source: 'token_program:1' },
        ];
        const view = await market();
        const metas = await resolveMetadataAccounts(accounts, {
            strategyProgram,
            wallet,
            market: view,
            marketState: view.marketState,
        });
        expect(metas).toEqual([
            { address: wallet, role: AccountRole.READONLY_SIGNER },
            { address: key(8), role: AccountRole.WRITABLE },
            { address: await associatedTokenAddress(wallet, mintA, TOKEN_PROGRAM_ADDRESS), role: AccountRole.WRITABLE },
            {
                address: await associatedTokenAddress(wallet, mintB, TOKEN_2022_PROGRAM_ADDRESS),
                role: AccountRole.WRITABLE,
            },
            { address: key(16), role: AccountRole.WRITABLE },
            { address: key(17), role: AccountRole.WRITABLE },
            { address: mintA, role: AccountRole.READONLY },
            { address: mintB, role: AccountRole.READONLY },
            { address: TOKEN_PROGRAM_ADDRESS, role: AccountRole.READONLY },
            { address: TOKEN_2022_PROGRAM_ADDRESS, role: AccountRole.READONLY },
        ]);
    });

    it('resolves pda, ata and input sources', async () => {
        const accounts: MetadataAccount[] = [
            { name: 'position', source: 'pda:strategy:str:position,key:market_state,key:wallet,arg:epoch' },
            { name: 'other', source: `pda:${key(3)}:hex:ff` },
            { name: 'reward', source: 'ata:wallet,input:reward_mint', writable: true },
            { name: 'reward_mint', source: 'input:reward_mint' },
            { name: 'market', source: 'market' },
            { name: 'program', source: 'strategy_program' },
            { name: 'system', source: 'system_program' },
        ];
        const view = await market();
        const metas = await resolveMetadataAccounts(accounts, {
            strategyProgram,
            wallet,
            market: view,
            marketState: view.marketState,
            args: { epoch: encodeArg('u16', 3) },
            inputs: { reward_mint: key(20) },
            tokenPrograms: { [key(20)]: TOKEN_2022_PROGRAM_ADDRESS },
        });
        const [position] = await getProgramDerivedAddress({
            programAddress: strategyProgram,
            seeds: [new TextEncoder().encode('position'), bytes(key(8)), bytes(wallet), new Uint8Array([3, 0])],
        });
        const [other] = await getProgramDerivedAddress({ programAddress: key(3), seeds: [new Uint8Array([0xff])] });
        expect(metas.map((a) => a.address)).toEqual([
            position,
            other,
            await associatedTokenAddress(wallet, key(20), TOKEN_2022_PROGRAM_ADDRESS),
            key(20),
            view.market,
            strategyProgram,
            SYSTEM_PROGRAM_ADDRESS,
        ]);
    });

    it('resolves account references to earlier accounts', async () => {
        const accounts: MetadataAccount[] = [
            { name: 'bear_mint', source: 'pda:strategy:str:bear,key:market_state', writable: true },
            { name: 'bear_vault', source: 'ata:market_state,account:bear_mint', writable: true },
            { name: 'bear_program', source: 'token_program_of:account:bear_mint' },
            { name: 'receipt', source: 'pda:strategy:key:account:bear_vault' },
            { name: 'again', source: 'account:bear_vault' },
        ];
        const marketState = key(8);
        const [bearMint] = await getProgramDerivedAddress({
            programAddress: strategyProgram,
            seeds: [new TextEncoder().encode('bear'), bytes(marketState)],
        });
        const bearVault = await associatedTokenAddress(marketState, bearMint, TOKEN_2022_PROGRAM_ADDRESS);
        const [receipt] = await getProgramDerivedAddress({
            programAddress: strategyProgram,
            seeds: [bytes(bearVault)],
        });
        const metas = await resolveMetadataAccounts(accounts, {
            strategyProgram,
            marketState,
            tokenPrograms: { [bearMint]: TOKEN_2022_PROGRAM_ADDRESS },
        });
        expect(metas.map((meta) => meta.address)).toEqual([
            bearMint,
            bearVault,
            TOKEN_2022_PROGRAM_ADDRESS,
            receipt,
            bearVault,
        ]);
    });

    it('takes a three-part ata’s token program from its source, without looking the mint up', async () => {
        const marketState = key(8);
        const [mint] = await getProgramDerivedAddress({
            programAddress: strategyProgram,
            seeds: [new TextEncoder().encode('bear'), bytes(marketState)],
        });
        const accounts: MetadataAccount[] = [
            { name: 'program', source: `fixed:${TOKEN_2022_PROGRAM_ADDRESS}` },
            { name: 'mint', source: 'pda:strategy:str:bear,key:market_state' },
            { name: 'vault', source: 'ata:market_state,account:mint,account:program' },
            // The given program wins even over one passed in for the mint.
            { name: 'classic', source: `ata:market_state,account:mint,fixed:${TOKEN_PROGRAM_ADDRESS}` },
        ];
        // No tokenPrograms and no rpc: a lookup would fail.
        const metas = await resolveMetadataAccounts(accounts, { strategyProgram, marketState });
        expect(metas.map((meta) => meta.address)).toEqual([
            TOKEN_2022_PROGRAM_ADDRESS,
            mint,
            await associatedTokenAddress(marketState, mint, TOKEN_2022_PROGRAM_ADDRESS),
            await associatedTokenAddress(marketState, mint, TOKEN_PROGRAM_ADDRESS),
        ]);
        const both = await resolveMetadataAccounts(accounts.slice(0, 4), {
            strategyProgram,
            marketState,
            tokenPrograms: { [mint]: TOKEN_2022_PROGRAM_ADDRESS },
        });
        expect(both[3]!.address).toBe(await associatedTokenAddress(marketState, mint, TOKEN_PROGRAM_ADDRESS));
        // A two-part ata still needs the mint's program.
        await expect(
            resolveMetadataAccounts(
                accounts.slice(0, 2).concat({ name: 'v', source: 'ata:market_state,account:mint' }),
                {
                    strategyProgram,
                    marketState,
                },
            ),
        ).rejects.toThrow('pass tokenPrograms or rpc');
    });

    it('gives every address by name, starting from the caller’s accounts', async () => {
        const marketState = key(8);
        const accounts: MetadataAccount[] = [
            { name: 'first', source: 'account:given' },
            { name: 'given', source: 'market' },
            { name: 'after', source: 'account:given' },
        ];
        const list = await resolveMetadataAccountList(accounts, {
            strategyProgram,
            marketState,
            accounts: { given: key(5) },
        });
        const market = await marketPda(strategyProgram, marketState);
        // `given` is the caller's until the list's own `given` resolves.
        expect(list.metas.map((meta) => meta.address)).toEqual([key(5), market, market]);
        expect(list.addresses).toEqual({ given: market, first: key(5), after: market });
        // The caller's map is left as it was.
        const callers = { given: key(5) };
        await resolveMetadataAccounts(accounts, { strategyProgram, marketState, accounts: callers });
        expect(callers).toEqual({ given: key(5) });
    });

    it('refuses later, unknown and ambiguous account references', async () => {
        const context = { strategyProgram, marketState: key(8) };
        const resolve = (accounts: MetadataAccount[]) => resolveMetadataAccounts(accounts, context);
        await expect(
            resolve([
                { name: 'a', source: 'account:b' },
                { name: 'b', source: 'market_state' },
            ]),
        ).rejects.toThrow('"account:b" needs an earlier account named "b"');
        await expect(resolve([{ name: 'a', source: 'ata:market_state,account:a' }])).rejects.toThrow(
            '"account:a" needs an earlier account named "a"',
        );
        await expect(resolve([{ name: 'a', source: 'account:constructor' }])).rejects.toThrow(
            '"account:constructor" needs an earlier account named "constructor"',
        );
        await expect(
            resolve([
                { name: 'a', source: 'market_state' },
                { name: 'a', source: 'market' },
                { name: 'c', source: 'account:a' },
            ]),
        ).rejects.toThrow('"account:a" is ambiguous: more than one account is named "a"');
        // Outside an account list there are no earlier accounts.
        await expect(resolveAccountSource('account:a', context)).rejects.toThrow('needs an earlier account');
    });

    it('finds only values that were passed, never Object.prototype’s', async () => {
        const context = { strategyProgram, inputs: {}, args: {}, tokenPrograms: {} };
        await expect(resolveAccountSource('input:toString', context)).rejects.toThrow('missing input "toString"');
        await expect(resolveAccountSource('input:constructor', context)).rejects.toThrow('missing input "constructor"');
        await expect(resolveAccountSource('pda:strategy:arg:constructor', context)).rejects.toThrow(
            'seed needs argument "constructor"',
        );
        await expect(resolveAccountSource('pda:strategy:arg:__proto__', context)).rejects.toThrow(
            'seed needs argument "__proto__"',
        );
        expect(() => encodeArgs([{ name: 'constructor', type: 'u8' }], {})).toThrow('missing argument "constructor"');
        expect(() => encodeArgs([{ name: 'valueOf', type: 'u8' }], {})).toThrow('missing argument "valueOf"');
        // Such names still work when they are passed.
        const encoded = encodeArgs(
            [
                { name: '__proto__', type: 'u8' },
                { name: 'constructor', type: 'u16' },
            ],
            JSON.parse('{"__proto__": 7, "constructor": 258}'),
        );
        expect(Object.keys(encoded)).toEqual(['__proto__', 'constructor']);
        expect(hex(encoded['__proto__']!)).toBe('07');
        expect(hex(encoded['constructor']!)).toBe('0201');
        const [pda] = await getProgramDerivedAddress({ programAddress: strategyProgram, seeds: [new Uint8Array([7])] });
        expect(await resolveAccountSource('pda:strategy:arg:__proto__', { strategyProgram, args: encoded })).toBe(pda);
        await expect(
            resolveAccountSource('input:toString', { strategyProgram, inputs: { toString: key(4) } }),
        ).resolves.toBe(key(4));
    });

    it('looks up an unknown mint’s token program over RPC', async () => {
        const calls: string[] = [];
        const rpc = {
            getAccountInfo(address: Address) {
                calls.push(address);
                return { send: async () => ({ value: { owner: TOKEN_2022_PROGRAM_ADDRESS } }) };
            },
        } as unknown as Rpc<GetAccountInfoApi>;
        const address = await resolveAccountSource('token_program_of:input:m', {
            strategyProgram,
            inputs: { m: key(21) },
            rpc,
        });
        expect(address).toBe(TOKEN_2022_PROGRAM_ADDRESS);
        expect(calls).toEqual([key(21)]);
    });

    it('fails clearly on missing values', async () => {
        await expect(resolveAccountSource('input:x', { strategyProgram })).rejects.toThrow('missing input "x"');
        await expect(resolveAccountSource('vault:0', { strategyProgram })).rejects.toThrow('needs a market');
        await expect(
            resolveAccountSource('token_program_of:input:x', { strategyProgram, inputs: { x: key(1) } }),
        ).rejects.toThrow('pass tokenPrograms or rpc');
    });
});

describe('init', () => {
    const tokenPrograms = { [mintA]: TOKEN_PROGRAM_ADDRESS, [mintB]: TOKEN_2022_PROGRAM_ADDRESS };

    it('resolves the constant-product pool: PDA market state, init data and ATA vaults', async () => {
        const init = sampleMetadata().init as MetadataInit;
        const resolved = await resolveInit({
            init,
            strategyProgram,
            creator: wallet,
            args: { fee_bps: 30 },
            inputs: { mint_a: mintA, mint_b: mintB },
            tokenPrograms,
        });
        const [pool] = await getProgramDerivedAddress({
            programAddress: strategyProgram,
            seeds: [new TextEncoder().encode('pool'), bytes(mintA), bytes(mintB), new Uint8Array([30, 0])],
        });
        expect(resolved.marketState).toBe(pool);
        expect(resolved.marketStateSigns).toBe(false);
        expect(resolved.market).toBe(await marketPda(strategyProgram, pool));
        expect(hex(resolved.initData)).toBe('1e00');
        expect(resolved.strategyAccounts).toEqual([
            { address: mintA, role: AccountRole.READONLY },
            { address: mintB, role: AccountRole.READONLY },
            { address: await associatedTokenAddress(pool, mintA, TOKEN_PROGRAM_ADDRESS), role: AccountRole.WRITABLE },
            {
                address: await associatedTokenAddress(pool, mintB, TOKEN_2022_PROGRAM_ADDRESS),
                role: AccountRole.WRITABLE,
            },
            { address: TOKEN_PROGRAM_ADDRESS, role: AccountRole.READONLY },
            { address: TOKEN_2022_PROGRAM_ADDRESS, role: AccountRole.READONLY },
            { address: ASSOCIATED_TOKEN_PROGRAM_ADDRESS, role: AccountRole.READONLY },
        ]);

        const { instruction } = await buildCreateMarketFromMetadata({
            init,
            strategyProgram,
            creator: wallet,
            args: { fee_bps: 30 },
            inputs: { mint_a: mintA, mint_b: mintB },
            tokenPrograms,
            maxCreatorLamports: 5_000_000n,
        });
        expect(instruction).toEqual(
            await createMarket({
                creator: wallet,
                strategyProgram,
                marketState: pool,
                initData: resolved.initData,
                maxCreatorLamports: 5_000_000n,
                strategyAccounts: resolved.strategyAccounts,
            }),
        );
    });

    it('uses a new keypair market state by default, which signs', async () => {
        const init: MetadataInit = { accounts: [{ name: 'state', source: 'market_state' }] };
        const resolved = await resolveInit({ init, strategyProgram, creator: wallet, marketState: key(40) });
        expect(resolved).toMatchObject({ marketState: key(40), marketStateSigns: true, initData: new Uint8Array() });
        expect(resolved.strategyAccounts).toEqual([{ address: key(40), role: AccountRole.READONLY }]);
        await expect(resolveInit({ init, strategyProgram, creator: wallet })).rejects.toThrow('new market state');
        await expect(
            resolveInit({
                init: { accounts: [{ name: 'm', source: 'mint:0' }] },
                strategyProgram,
                creator: wallet,
                marketState: key(40),
            }),
        ).rejects.toThrow('before the market exists');
    });
});

describe('seed', () => {
    const seeder = key(31);
    const escrows = [key(32), key(33)];

    async function seededPool(mints: Address[], fee: number): Promise<Address> {
        const [pool] = await getProgramDerivedAddress({
            programAddress: strategyProgram,
            seeds: [
                new TextEncoder().encode('seeded'),
                bytes(seeder),
                bytes(mints[0]!),
                bytes(mints[1]!),
                new Uint8Array([fee & 0xff, fee >> 8]),
            ],
        });
        return pool;
    }

    it('builds the seed data from the args', () => {
        const seed = sampleMetadata().seed as MetadataSeed;
        expect(hex(buildSeedData(seed, { fee_bps: 30 }))).toBe('1e00');
        expect(hex(buildSeedData({}, {}))).toBe('');
        expect(() => buildSeedData(seed, {})).toThrow('missing argument "fee_bps"');
    });

    it('resolves the constant-product pool a seeder opens, with Token and Token-2022 mints', async () => {
        const seed = sampleMetadata().seed as MetadataSeed;
        const resolved = await resolveSeedAccounts({
            seed,
            strategyProgram,
            seeder,
            mints: [mintA, mintB],
            tokenPrograms: [TOKEN_PROGRAM_ADDRESS, TOKEN_2022_PROGRAM_ADDRESS],
            escrows,
            args: { fee_bps: 300 },
        });
        const pool = await seededPool([mintA, mintB], 300);
        expect(resolved.marketState).toBe(pool);
        expect(resolved.market).toBe(await marketPda(strategyProgram, pool));
        expect(hex(resolved.seedData)).toBe('2c01');
        expect(resolved.accounts).toEqual([
            { address: await associatedTokenAddress(pool, mintA, TOKEN_PROGRAM_ADDRESS), role: AccountRole.WRITABLE },
            {
                address: await associatedTokenAddress(pool, mintB, TOKEN_2022_PROGRAM_ADDRESS),
                role: AccountRole.WRITABLE,
            },
            { address: ASSOCIATED_TOKEN_PROGRAM_ADDRESS, role: AccountRole.READONLY },
        ]);

        // Index i is the seeder's mint i, so swapping the mints gives another pool.
        const swapped = await resolveSeedAccounts({
            seed,
            strategyProgram,
            seeder,
            mints: [mintB, mintA],
            tokenPrograms: [TOKEN_2022_PROGRAM_ADDRESS, TOKEN_PROGRAM_ADDRESS],
            args: { fee_bps: 300 },
        });
        const swappedPool = await seededPool([mintB, mintA], 300);
        expect(swapped.marketState).toBe(swappedPool);
        expect(swapped.accounts[0]!.address).toBe(
            await associatedTokenAddress(swappedPool, mintB, TOKEN_2022_PROGRAM_ADDRESS),
        );
    });

    it('resolves the seeder-only sources', async () => {
        const seed: MetadataSeed = {
            accounts: [
                { name: 'seeder', source: 'seeder' },
                { name: 'escrow', source: 'escrow:1', writable: true },
                { name: 'lp', source: 'lp_recipient' },
                { name: 'lp_account', source: 'ata:lp_recipient,mint:0', writable: true },
                { name: 'program_b', source: 'token_program:1' },
                { name: 'program_of_b', source: 'token_program_of:mint:1' },
                { name: 'state', source: 'market_state' },
                { name: 'market', source: 'market' },
            ],
        };
        const resolved = await resolveSeedAccounts({
            seed,
            strategyProgram,
            seeder,
            mints: [mintA, mintB],
            tokenPrograms: [TOKEN_PROGRAM_ADDRESS, TOKEN_2022_PROGRAM_ADDRESS],
            escrows,
            lpRecipient: key(34),
            marketState: key(35),
        });
        expect(resolved.marketState).toBe(key(35));
        expect(hex(resolved.seedData)).toBe('');
        expect(resolved.accounts.map((a) => a.address)).toEqual([
            seeder,
            escrows[1],
            key(34),
            await associatedTokenAddress(key(34), mintA, TOKEN_PROGRAM_ADDRESS),
            TOKEN_2022_PROGRAM_ADDRESS,
            TOKEN_2022_PROGRAM_ADDRESS,
            key(35),
            await marketPda(strategyProgram, key(35)),
        ]);
    });

    it('fails clearly on missing or inconsistent inputs', async () => {
        const seed = sampleMetadata().seed as MetadataSeed;
        const base = {
            strategyProgram,
            seeder,
            mints: [mintA, mintB],
            tokenPrograms: [TOKEN_PROGRAM_ADDRESS, TOKEN_2022_PROGRAM_ADDRESS],
            args: { fee_bps: 30 },
        };
        await expect(resolveSeedAccounts({ ...base, seed, tokenPrograms: [TOKEN_PROGRAM_ADDRESS] })).rejects.toThrow(
            'one token program per seeded mint',
        );
        await expect(resolveSeedAccounts({ ...base, seed: {} })).rejects.toThrow('pass marketState');
        await expect(resolveSeedAccounts({ ...base, seed, marketState: key(35) })).rejects.toThrow('differs');
        await expect(
            resolveSeedAccounts({ ...base, seed: { market_state: 'market' }, marketState: key(35) }),
        ).rejects.toThrow('the market itself');
        await expect(
            resolveSeedAccounts({
                ...base,
                seed: { accounts: [{ name: 'e', source: 'escrow:0' }] },
                marketState: key(35),
            }),
        ).rejects.toThrow("needs the seeder's escrows");
        await expect(resolveAccountSource('seeder', { strategyProgram })).rejects.toThrow('needs a seeder');
    });
});

describe('decodeSeedData', () => {
    const seed = {
        args: [
            { name: 'fee', type: 'u16' },
            { name: 'cap', type: 'u64' },
            { name: 'offset', type: 'i64' },
            { name: 'open', type: 'bool' },
            { name: 'owner', type: 'pubkey' },
            { name: 'note', type: 'string' },
            { name: '__proto__', type: 'bytes' },
        ],
    } satisfies MetadataSeed;
    const values = Object.fromEntries([
        ['fee', 30],
        ['cap', (1n << 64n) - 1n],
        ['offset', -5n],
        ['open', true],
        ['owner', TOKEN_PROGRAM_ADDRESS],
        ['note', 'héllo'],
        ['__proto__', new Uint8Array([1, 2, 3])],
    ]);

    it('reverses buildSeedData', () => {
        const decoded = decodeSeedData(seed, buildSeedData(seed, values));
        expect(Object.entries(decoded)).toEqual(Object.entries(values));
        expect(decodeSeedData({}, new Uint8Array())).toEqual({});
    });

    it('refuses bytes that are not exactly the arguments', () => {
        const data = buildSeedData(seed, values);
        expect(() => decodeSeedData(seed, data.subarray(0, -1))).toThrow(/"__proto__"/);
        expect(() => decodeSeedData(seed, new Uint8Array([...data, 0]))).toThrow(/1 bytes after/);
        const badBool = Uint8Array.from(data);
        badBool[18] = 2;
        expect(() => decodeSeedData(seed, badBool)).toThrow(/"open"/);
        expect(() => decodeSeedData({}, new Uint8Array(1))).toThrow(/1 bytes after/);
    });
});

// Turns a metadata `init` or `seed` description into real instruction data and accounts,
// so a launcher can render a market-creation form for any strategy, and a seeder can
// fund a market through any strategy, without strategy-specific code.

import {
    AccountRole,
    getAddressDecoder,
    getAddressEncoder,
    getI64Decoder,
    getI64Encoder,
    getProgramDerivedAddress,
    getU16Decoder,
    getU16Encoder,
    getU32Decoder,
    getU32Encoder,
    getU64Decoder,
    getU64Encoder,
    getU8Decoder,
    getU8Encoder,
    isAddress,
    transformDecoder,
    type AccountMeta,
    type Address,
    type Decoder,
    type GetAccountInfoApi,
    type ReadonlyUint8Array,
    type Rpc,
} from '@solana/kit';

import { getBorshBytesCodec, getBorshStringCodec } from './codecs.js';
import {
    ASSOCIATED_TOKEN_PROGRAM_ADDRESS,
    SYSTEM_PROGRAM_ADDRESS,
    TOKEN_2022_PROGRAM_ADDRESS,
    TOKEN_PROGRAM_ADDRESS,
} from './constants.js';
import { createMarket, type PipelineInstruction } from './instructions.js';
import {
    hexToBytes,
    parseAccountSource,
    sourceAccountRefs,
    sourceNeedsMarket,
    type AccountSource,
    type ArgType,
    type MetadataAccount,
    type MetadataArg,
    type MetadataInit,
    type MetadataSeed,
} from './metadata.js';
import { associatedTokenAddress, marketPda } from './pda.js';
import type { MarketView } from './quote.js';

/** A value for one metadata argument. Integers may be given as decimal strings. */
export type ArgValue = bigint | number | string | boolean | ReadonlyUint8Array;

/** Thrown when an init or seed description can't be turned into an instruction. */
export class MetadataInstructionError extends Error {
    override name = 'MetadataInstructionError';
}

/** Everything account sources may refer to. Leave out what doesn't apply. */
export type SourceContext = {
    strategyProgram: Address;
    /** The user's wallet; the creator for `init`. */
    wallet?: Address;
    marketState?: Address;
    /** Mints, vaults and token programs, for an existing market. */
    market?: MarketView;
    /** What a seeder passes to `pipeline_seed_liquidity`, for `seed`. */
    seed?: SeedSourceContext;
    /** Values for `input:<name>` sources. */
    inputs?: Record<string, Address>;
    /** Encoded arguments, for `arg:<name>` seeds. */
    args?: Record<string, Uint8Array>;
    /**
     * Addresses of accounts already resolved, by name, for `account:<name>` sources.
     * {@link resolveMetadataAccounts} fills this in as it goes.
     */
    accounts?: Record<string, Address>;
    /**
     * The token program owning each mint, for `ata:` and `token_program_of:` sources whose
     * mint isn't one of the market's. Looked up with `rpc` if missing.
     */
    tokenPrograms?: Record<string, Address>;
    rpc?: Rpc<GetAccountInfoApi>;
};

/**
 * The seeder's side of `pipeline_seed_liquidity`. `mint:i` and `token_program:i` resolve
 * to `mints[i]` and `tokenPrograms[i]`, in the order the seeder passes them.
 */
export type SeedSourceContext = {
    seeder: Address;
    mints: readonly Address[];
    /** One per mint. */
    tokenPrograms: readonly Address[];
    /** The seeder's escrow for each mint, for `escrow:i` sources. */
    escrows?: readonly Address[];
    lpRecipient?: Address;
};

const addressEncoder = getAddressEncoder();
const utf8 = new TextEncoder();

/** Anchor's instruction discriminator, `sha256("global:<name>")[..8]`. */
export async function anchorDiscriminator(name: string): Promise<Uint8Array> {
    const digest = await crypto.subtle.digest('SHA-256', utf8.encode(`global:${name}`));
    return new Uint8Array(digest).slice(0, 8);
}

function fail(message: string): never {
    throw new MetadataInstructionError(message);
}

/**
 * `record[key]` when `record` has `key` as its own property. Names come from metadata, and
 * a name such as `constructor` or `toString` must not find `Object.prototype`'s.
 */
function own<T>(record: Readonly<Record<string, T>> | undefined, key: string): T | undefined {
    return record !== undefined && Object.hasOwn(record, key) ? record[key] : undefined;
}

/** Sets `record[key]` as an own property, even for `__proto__`. */
function setOwn<T>(record: Record<string, T>, key: string, value: T): void {
    Object.defineProperty(record, key, { value, enumerable: true, writable: true, configurable: true });
}

function integer(value: ArgValue, name: string): bigint {
    if (typeof value === 'bigint') {
        return value;
    }
    if (typeof value === 'number' && Number.isSafeInteger(value)) {
        return BigInt(value);
    }
    if (typeof value === 'string' && /^-?\d+$/.test(value.trim())) {
        return BigInt(value.trim());
    }
    return fail(`argument "${name}" must be an integer`);
}

const INTEGER_RANGES: Partial<Record<ArgType, [bigint, bigint]>> = {
    u8: [0n, 0xffn],
    u16: [0n, 0xffffn],
    u32: [0n, 0xffff_ffffn],
    u64: [0n, 0xffff_ffff_ffff_ffffn],
    i64: [-(1n << 63n), (1n << 63n) - 1n],
};

/** Borsh-encodes one argument value as its declared type. */
export function encodeArg(type: ArgType, value: ArgValue, name = 'value'): Uint8Array {
    const range = INTEGER_RANGES[type];
    if (range) {
        const n = integer(value, name);
        if (n < range[0] || n > range[1]) {
            fail(`argument "${name}" is out of range for ${type}`);
        }
        switch (type) {
            case 'u8':
                return getU8Encoder().encode(Number(n)) as Uint8Array;
            case 'u16':
                return getU16Encoder().encode(Number(n)) as Uint8Array;
            case 'u32':
                return getU32Encoder().encode(Number(n)) as Uint8Array;
            case 'u64':
                return getU64Encoder().encode(n) as Uint8Array;
            default:
                return getI64Encoder().encode(n) as Uint8Array;
        }
    }
    switch (type) {
        case 'bool':
            if (value === true || value === 'true') {
                return new Uint8Array([1]);
            }
            if (value === false || value === 'false') {
                return new Uint8Array([0]);
            }
            return fail(`argument "${name}" must be a boolean`);
        case 'pubkey':
            if (typeof value !== 'string' || !isAddress(value)) {
                return fail(`argument "${name}" must be an address`);
            }
            return addressEncoder.encode(value) as Uint8Array;
        case 'bytes': {
            let bytes: ReadonlyUint8Array;
            if (value instanceof Uint8Array) {
                bytes = value;
            } else if (typeof value === 'string' && /^(?:0x)?(?:[0-9a-fA-F]{2})*$/.test(value)) {
                bytes = hexToBytes(value.replace(/^0x/, ''));
            } else {
                return fail(`argument "${name}" must be bytes or a hex string`);
            }
            return getBorshBytesCodec().encode(bytes) as Uint8Array;
        }
        case 'string':
            if (typeof value !== 'string') {
                return fail(`argument "${name}" must be a string`);
            }
            return getBorshStringCodec().encode(value) as Uint8Array;
        default:
            return fail(`unknown argument type "${type as string}"`);
    }
}

/** Encodes every argument by name. Fails on a missing value. */
export function encodeArgs(
    specs: readonly MetadataArg[],
    values: Record<string, ArgValue>,
): Record<string, Uint8Array> {
    const encoded: Record<string, Uint8Array> = {};
    for (const spec of specs) {
        const value = own(values, spec.name);
        if (value === undefined) {
            fail(`missing argument "${spec.name}"`);
        }
        setOwn(encoded, spec.name, encodeArg(spec.type, value, spec.name));
    }
    return encoded;
}

function concat(parts: readonly Uint8Array[]): Uint8Array {
    const total = parts.reduce((sum, part) => sum + part.length, 0);
    const out = new Uint8Array(total);
    let offset = 0;
    for (const part of parts) {
        out.set(part, offset);
        offset += part.length;
    }
    return out;
}

function parsed(text: string): AccountSource {
    const source = parseAccountSource(text);
    return typeof source === 'string' ? fail(source) : source;
}

function marketIndex(context: SourceContext, kind: string, index: number) {
    const market = context.market ?? fail(`"${kind}:${index}" needs a market`);
    const mint = market.mints[index] ?? fail(`the market has no mint ${index}`);
    return { market, mint, vault: market.vaults[index], tokenProgram: market.tokenPrograms[index] };
}

/** Mint `index` and its token program: the seeded mint for `seed`, else the market's. */
function mintAt(context: SourceContext, kind: string, index: number) {
    if (context.seed) {
        const mint = context.seed.mints[index] ?? fail(`no seeded mint ${index}`);
        return { mint, tokenProgram: context.seed.tokenPrograms[index] };
    }
    const { mint, tokenProgram } = marketIndex(context, kind, index);
    return { mint, tokenProgram };
}

async function tokenProgramOf(context: SourceContext, mint: Address): Promise<Address> {
    const seeded = context.seed?.mints.indexOf(mint) ?? -1;
    if (seeded >= 0 && context.seed?.tokenPrograms[seeded]) {
        return context.seed.tokenPrograms[seeded];
    }
    const index = context.market?.mints.indexOf(mint) ?? -1;
    if (index >= 0 && context.market?.tokenPrograms[index]) {
        return context.market.tokenPrograms[index];
    }
    const known = own(context.tokenPrograms, mint);
    if (known) {
        return known;
    }
    if (!context.rpc) {
        return fail(`token program of ${mint} unknown: pass tokenPrograms or rpc`);
    }
    const { value } = await context.rpc
        .getAccountInfo(mint, { encoding: 'base64', dataSlice: { offset: 0, length: 0 } })
        .send();
    if (!value || (value.owner !== TOKEN_PROGRAM_ADDRESS && value.owner !== TOKEN_2022_PROGRAM_ADDRESS)) {
        return fail(`${mint} is not a token mint`);
    }
    return value.owner;
}

/** Resolves an account source to an address. */
export async function resolveAccountSource(source: string | AccountSource, context: SourceContext): Promise<Address> {
    const s = typeof source === 'string' ? parsed(source) : source;
    switch (s.kind) {
        case 'wallet':
            return context.wallet ?? fail('"wallet" needs a wallet');
        case 'market_state':
            return context.marketState ?? context.market?.marketState ?? fail('"market_state" needs a market state');
        case 'market': {
            if (context.market) {
                return context.market.market;
            }
            const marketState = context.marketState ?? fail('"market" needs a market state');
            return marketPda(context.strategyProgram, marketState);
        }
        case 'strategy_program':
            return context.strategyProgram;
        case 'system_program':
            return SYSTEM_PROGRAM_ADDRESS;
        case 'associated_token_program':
            return ASSOCIATED_TOKEN_PROGRAM_ADDRESS;
        case 'seeder':
            return context.seed?.seeder ?? fail('"seeder" needs a seeder');
        case 'lp_recipient':
            return context.seed?.lpRecipient ?? fail('"lp_recipient" needs an LP recipient');
        case 'escrow': {
            const escrows = context.seed?.escrows ?? fail(`"escrow:${s.index}" needs the seeder's escrows`);
            return escrows[s.index] ?? fail(`no escrow for mint ${s.index}`);
        }
        case 'mint':
            return mintAt(context, s.kind, s.index).mint;
        case 'vault':
            return marketIndex(context, s.kind, s.index).vault ?? fail(`the market has no vault ${s.index}`);
        case 'token_program':
            return mintAt(context, s.kind, s.index).tokenProgram ?? fail(`no token program for mint ${s.index}`);
        case 'wallet_token_account': {
            const { mint, tokenProgram } = marketIndex(context, s.kind, s.index);
            const wallet = context.wallet ?? fail('"wallet_token_account" needs a wallet');
            return associatedTokenAddress(wallet, mint, tokenProgram ?? (await tokenProgramOf(context, mint)));
        }
        case 'fixed':
            return s.address;
        case 'input': {
            const value = own(context.inputs, s.name) ?? fail(`missing input "${s.name}"`);
            return isAddress(value) ? value : fail(`input "${s.name}" is not an address`);
        }
        case 'account':
            return (
                own(context.accounts, s.name) ?? fail(`"account:${s.name}" needs an earlier account named "${s.name}"`)
            );
        case 'ata': {
            const owner = await resolveAccountSource(s.owner, context);
            const mint = await resolveAccountSource(s.mint, context);
            const tokenProgram = s.tokenProgram
                ? await resolveAccountSource(s.tokenProgram, context)
                : await tokenProgramOf(context, mint);
            return associatedTokenAddress(owner, mint, tokenProgram);
        }
        case 'token_program_of':
            return tokenProgramOf(context, await resolveAccountSource(s.mint, context));
        case 'pda': {
            const seeds: Uint8Array[] = [];
            for (const seed of s.seeds) {
                switch (seed.kind) {
                    case 'str':
                        seeds.push(utf8.encode(seed.text));
                        break;
                    case 'hex':
                        seeds.push(seed.bytes);
                        break;
                    case 'key':
                        seeds.push(
                            addressEncoder.encode(await resolveAccountSource(seed.source, context)) as Uint8Array,
                        );
                        break;
                    case 'arg': {
                        const bytes = own(context.args, seed.name) ?? fail(`seed needs argument "${seed.name}"`);
                        if (bytes.length > 32) {
                            fail(`argument "${seed.name}" is longer than 32 bytes and can't be a seed`);
                        }
                        seeds.push(bytes);
                        break;
                    }
                }
            }
            const programAddress = s.program === 'strategy' ? context.strategyProgram : s.program;
            const [pda] = await getProgramDerivedAddress({ programAddress, seeds });
            return pda;
        }
    }
}

function role(account: MetadataAccount): AccountRole {
    if (account.signer) {
        return account.writable ? AccountRole.WRITABLE_SIGNER : AccountRole.READONLY_SIGNER;
    }
    return account.writable ? AccountRole.WRITABLE : AccountRole.READONLY;
}

/** A resolved account list: the metas in order, and every address by account name. */
export type ResolvedAccountList = {
    metas: AccountMeta[];
    /**
     * The list's addresses by `name`, plus any `context.accounts` passed in. Use it for
     * `account:<name>` sources elsewhere, such as an argument's `decimals_of`.
     */
    addresses: Record<string, Address>;
};

/**
 * Resolves an ordered account list. An `account:<name>` source is the address of the
 * account with that name before it in the list; a name that more than one account in the
 * list has can't be referred to. Names in `context.accounts` are visible from the start,
 * and an account in the list with the same name replaces one from the point it resolves.
 */
export async function resolveMetadataAccountList(
    accounts: readonly MetadataAccount[],
    context: SourceContext,
): Promise<ResolvedAccountList> {
    const counts = new Map<string, number>();
    for (const account of accounts) {
        counts.set(account.name, (counts.get(account.name) ?? 0) + 1);
    }
    const addresses: Record<string, Address> = {};
    for (const name of Object.keys(context.accounts ?? {})) {
        setOwn(addresses, name, own(context.accounts, name)!);
    }
    const scoped: SourceContext = { ...context, accounts: addresses };
    const metas: AccountMeta[] = [];
    for (const account of accounts) {
        const source = parsed(account.source);
        for (const name of sourceAccountRefs(source)) {
            if ((counts.get(name) ?? 0) > 1) {
                fail(`"account:${name}" is ambiguous: more than one account is named "${name}"`);
            }
        }
        const address = await resolveAccountSource(source, scoped);
        // Only accounts before the next one are visible to it, so a reference never
        // depends on itself or on a later account.
        setOwn(addresses, account.name, address);
        metas.push({ address, role: role(account) });
    }
    return { metas, addresses };
}

/** {@link resolveMetadataAccountList}'s metas. */
export async function resolveMetadataAccounts(
    accounts: readonly MetadataAccount[],
    context: SourceContext,
): Promise<AccountMeta[]> {
    return (await resolveMetadataAccountList(accounts, context)).metas;
}

/** What `create_market` needs from a strategy's `init` description. */
export type ResolvedInit = {
    marketState: Address;
    /** `true` when the market state is a new keypair that must sign the transaction. */
    marketStateSigns: boolean;
    /** The market's router account. */
    market: Address;
    initData: Uint8Array;
    strategyAccounts: AccountMeta[];
    /** The strategy accounts' addresses by name, for `account:<name>` in `decimals_of`. */
    accountAddresses: Record<string, Address>;
};

/**
 * Resolves a strategy's metadata `init` into `create_market` inputs. When the market
 * state is a `new_keypair` (the default), pass the new keypair's address as
 * `marketState`; it must sign.
 */
export async function resolveInit(input: {
    init: MetadataInit;
    strategyProgram: Address;
    creator: Address;
    marketState?: Address;
    args?: Record<string, ArgValue>;
    inputs?: Record<string, Address>;
    tokenPrograms?: Record<string, Address>;
    rpc?: Rpc<GetAccountInfoApi>;
}): Promise<ResolvedInit> {
    const specs = input.init.args ?? [];
    const args = encodeArgs(specs, input.args ?? {});
    const context: SourceContext = {
        strategyProgram: input.strategyProgram,
        wallet: input.creator,
        inputs: input.inputs,
        args,
        tokenPrograms: input.tokenPrograms,
        rpc: input.rpc,
    };
    const stateSource = input.init.market_state ?? 'new_keypair';
    let marketState: Address;
    let marketStateSigns: boolean;
    if (stateSource === 'new_keypair') {
        marketState = input.marketState ?? fail('pass the new market state keypair address as marketState');
        marketStateSigns = true;
    } else {
        const source = parsed(stateSource);
        if (sourceNeedsMarket(source) || source.kind === 'market_state' || source.kind === 'market') {
            fail(`init.market_state "${stateSource}" can't be resolved before the market exists`);
        }
        marketState = await resolveAccountSource(source, context);
        marketStateSigns = false;
    }
    context.marketState = marketState;
    for (const account of input.init.accounts ?? []) {
        if (sourceNeedsMarket(parsed(account.source))) {
            fail(`init account "${account.name}" refers to the market's mints before the market exists`);
        }
    }
    const list = await resolveMetadataAccountList(input.init.accounts ?? [], context);
    return {
        marketState,
        marketStateSigns,
        market: await marketPda(input.strategyProgram, marketState),
        initData: concat(specs.map((spec) => own(args, spec.name)!)),
        strategyAccounts: list.metas,
        accountAddresses: list.addresses,
    };
}

/** {@link resolveInit}, then the router's `create_market` instruction. */
export async function buildCreateMarketFromMetadata(
    input: Parameters<typeof resolveInit>[0] & { maxCreatorLamports: bigint },
): Promise<{ instruction: PipelineInstruction; resolved: ResolvedInit }> {
    const resolved = await resolveInit(input);
    const instruction = await createMarket({
        creator: input.creator,
        strategyProgram: input.strategyProgram,
        marketState: resolved.marketState,
        marketStateSigns: resolved.marketStateSigns,
        initData: resolved.initData,
        maxCreatorLamports: input.maxCreatorLamports,
        strategyAccounts: resolved.strategyAccounts,
    });
    return { instruction, resolved };
}

/** `SeedRequest.data` for a strategy's `seed` description: the Borsh-encoded args, in order. */
export function buildSeedData(seed: MetadataSeed, args: Record<string, ArgValue>): Uint8Array {
    const specs = seed.args ?? [];
    const encoded = encodeArgs(specs, args);
    return concat(specs.map((spec) => own(encoded, spec.name)!));
}

const ARG_DECODERS: Record<ArgType, () => Decoder<ArgValue>> = {
    u8: getU8Decoder,
    u16: getU16Decoder,
    u32: getU32Decoder,
    u64: getU64Decoder,
    i64: getI64Decoder,
    bool: () =>
        transformDecoder(getU8Decoder(), (byte) => (byte > 1 ? fail(`${byte} is not a Borsh boolean`) : byte === 1)),
    pubkey: getAddressDecoder,
    bytes: getBorshBytesCodec,
    string: getBorshStringCodec,
};

/**
 * The arguments {@link buildSeedData} encoded, by name: how a keeper gets
 * {@link resolveSeedAccounts}'s `args` from the seed data a launchpad recorded. Throws if
 * the bytes aren't exactly the described arguments, for example because the strategy's
 * description changed after the launch.
 */
export function decodeSeedData(seed: MetadataSeed, data: ReadonlyUint8Array): Record<string, ArgValue> {
    const values: Record<string, ArgValue> = {};
    let offset = 0;
    for (const spec of seed.args ?? []) {
        try {
            const [value, end] = ARG_DECODERS[spec.type]().read(data, offset);
            setOwn(values, spec.name, value);
            offset = end;
        } catch {
            fail(`the seed data has no valid ${spec.type} for argument "${spec.name}"`);
        }
    }
    if (offset !== data.length) {
        fail(`the seed data has ${data.length - offset} bytes after its last argument`);
    }
    return values;
}

/** What a seeder needs from a strategy's `seed` description. */
export type ResolvedSeed = {
    /** The new market state (fixed seed account 1). */
    marketState: Address;
    /** The new market's router account, for `register_existing_market`. */
    market: Address;
    /** `SeedRequest.data`. */
    seedData: Uint8Array;
    /**
     * The strategy's own seed accounts. They go after the five fixed seed accounts and the
     * three accounts per mint; transfer-hook accounts follow them.
     */
    accounts: AccountMeta[];
    /** The seed accounts' addresses by name, for `account:<name>` in `decimals_of`. */
    accountAddresses: Record<string, Address>;
};

/**
 * Resolves a strategy's metadata `seed` into the inputs of `pipeline_seed_liquidity`.
 * `mints` are in the order the seeder passes them, with one token program each. Pass
 * `marketState` when the description has no `market_state`.
 */
export async function resolveSeedAccounts(input: {
    seed: MetadataSeed;
    strategyProgram: Address;
    seeder: Address;
    mints: readonly Address[];
    /** One per mint. */
    tokenPrograms: readonly Address[];
    escrows?: readonly Address[];
    lpRecipient?: Address;
    marketState?: Address;
    args?: Record<string, ArgValue>;
    inputs?: Record<string, Address>;
    /** Token programs of mints other than the seeded ones. Looked up with `rpc` if missing. */
    otherTokenPrograms?: Record<string, Address>;
    rpc?: Rpc<GetAccountInfoApi>;
}): Promise<ResolvedSeed> {
    if (input.tokenPrograms.length !== input.mints.length) {
        fail('pass one token program per seeded mint');
    }
    if (input.escrows && input.escrows.length !== input.mints.length) {
        fail('pass one escrow per seeded mint');
    }
    const specs = input.seed.args ?? [];
    const args = encodeArgs(specs, input.args ?? {});
    const context: SourceContext = {
        strategyProgram: input.strategyProgram,
        seed: {
            seeder: input.seeder,
            mints: input.mints,
            tokenPrograms: input.tokenPrograms,
            escrows: input.escrows,
            lpRecipient: input.lpRecipient,
        },
        inputs: input.inputs,
        args,
        tokenPrograms: input.otherTokenPrograms,
        rpc: input.rpc,
    };
    let marketState: Address;
    const stateSource = input.seed.market_state;
    if (stateSource === undefined) {
        marketState = input.marketState ?? fail('the seed description has no market_state: pass marketState');
    } else {
        const source = parsed(stateSource);
        if (source.kind === 'market_state' || source.kind === 'market') {
            fail(`seed.market_state "${stateSource}" can't refer to the market itself`);
        }
        marketState = await resolveAccountSource(source, context);
        if (input.marketState !== undefined && input.marketState !== marketState) {
            fail(`marketState ${input.marketState} differs from seed.market_state (${marketState})`);
        }
    }
    context.marketState = marketState;
    const list = await resolveMetadataAccountList(input.seed.accounts ?? [], context);
    return {
        marketState,
        market: await marketPda(input.strategyProgram, marketState),
        seedData: concat(specs.map((spec) => own(args, spec.name)!)),
        accounts: list.metas,
        accountAddresses: list.addresses,
    };
}

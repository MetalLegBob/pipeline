// The extra accounts that transfers of a Token-2022 token with a transfer hook need. Mirrors
// `pipeline_client::hooks`, which says more about the rules.
//
// A hook program publishes its list in an account of its own, so it is untrusted: whatever
// it says that can't be worked out is a `HookError`.

import {
    AccountRole,
    getAddressDecoder,
    getAddressEncoder,
    getProgramDerivedAddress,
    isSolanaError,
    type AccountMeta,
    type Address,
} from '@solana/kit';

/** One transfer of a token, as the token program will be asked for it. */
export type HookTransfer = {
    source: Address;
    mint: Address;
    destination: Address;
    /** Who signs the transfer, which is also the source's owner. */
    authority: Address;
    /** Used if `destination` doesn't exist yet. */
    destinationOwner: Address;
};

/** Why a hook's accounts can't be worked out. */
export class HookError extends Error {}

/** Reads the first `bytes` of an account, or null if there is none. */
export type ReadAccount = (address: Address, bytes: number) => Promise<Uint8Array | null>;

/** `sha256("spl-transfer-hook-interface:execute")[..8]` */
const EXECUTE = new Uint8Array([105, 37, 101, 197, 75, 251, 102, 26]);
const ENTRY_LENGTH = 35;
/** More than this can't fit in a transaction beside the accounts of the call itself. */
const MAX_ENTRIES = 32;
/** Entries give offsets and lengths as single bytes, so no read ends past this. */
const DATA_READ_LIMIT = 512;
const LIST_READ_LIMIT = 65_536;
/** The hook's instruction is `EXECUTE`, then the amount as a u64. */
const INSTRUCTION_LENGTH = 16;

const encodeAddress = (address: Address) => new Uint8Array(getAddressEncoder().encode(address));
const decodeAddress = (bytes: Uint8Array) => getAddressDecoder().decode(bytes);

function slice(bytes: Uint8Array, start: number, length: number, what: string): Uint8Array {
    if (start + length > bytes.length) {
        throw new HookError(`it reads past the end of ${what}`);
    }
    return bytes.subarray(start, start + length);
}

/** The entries of a hook's account list, read as Token-2022's library reads them. */
function listEntries(data: Uint8Array): Uint8Array[] {
    const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
    const bad = () => new HookError('its account list is malformed');
    for (let start = 0; start + 12 <= data.length;) {
        const kind = data.subarray(start, start + 8);
        const end = start + 12 + view.getUint32(start + 8, true);
        if (kind.every((byte) => byte === 0) || end > data.length) {
            break;
        }
        if (kind.every((byte, i) => byte === EXECUTE[i])) {
            const first = start + 16;
            if (first > end || (end - first) % ENTRY_LENGTH !== 0) {
                throw bad();
            }
            const count = view.getUint32(start + 12, true);
            if (first + count * ENTRY_LENGTH > end) {
                throw bad();
            }
            if (count > MAX_ENTRIES) {
                throw new HookError(`it needs ${count} accounts, more than a transaction has room for`);
            }
            return Array.from({ length: count }, (_, i) =>
                data.subarray(first + i * ENTRY_LENGTH, first + (i + 1) * ENTRY_LENGTH),
            );
        }
        start = end;
    }
    throw bad();
}

/** Part of the hook's instruction data. The amount may not be known until the transaction runs. */
function instructionData(start: number, length: number): Uint8Array {
    if (start + length > INSTRUCTION_LENGTH) {
        throw new HookError('it reads past the end of the instruction');
    }
    if (start + length > EXECUTE.length) {
        throw new HookError("its accounts depend on the transfer's amount");
    }
    return EXECUTE.subarray(start, start + length);
}

async function derive(programAddress: Address, seeds: Uint8Array[]): Promise<Address> {
    try {
        return (await getProgramDerivedAddress({ programAddress, seeds }))[0];
    } catch (error) {
        if (isSolanaError(error)) {
            throw new HookError("it describes an address that can't be derived");
        }
        throw error;
    }
}

/** The accounts one transfer needs: the hook's list, each entry on it, then the hook program. */
async function resolveTransfer(hook: Address, transfer: HookTransfer, read: ReadAccount): Promise<AccountMeta[]> {
    const { source, mint, destination, authority } = transfer;
    const list = await derive(hook, [new TextEncoder().encode('extra-account-metas'), encodeAddress(mint)]);
    const program = { address: hook, role: AccountRole.READONLY };
    const listed = await read(list, LIST_READ_LIMIT);
    if (!listed?.length) {
        return [program]; // Token-2022 then calls the hook with the transfer's own accounts.
    }

    // The hook's accounts so far, which entries refer to by position, and which are writable.
    const keys = [source, mint, destination, authority, list];
    const writableKeys = new Set<Address>();
    const key = (index: number): Address => {
        const found = keys[index];
        if (!found) {
            throw new HookError("it refers to an account that isn't there");
        }
        return found;
    };
    const accountData = async (index: number, start: number, length: number): Promise<Uint8Array> => {
        const address = key(index);
        let data = await read(address, DATA_READ_LIMIT);
        if (!data && (address === source || address === destination)) {
            // The transaction creates it. Only its mint and owner are sure to be as they will be.
            const owner = address === source ? authority : transfer.destinationOwner;
            data = new Uint8Array([...encodeAddress(mint), ...encodeAddress(owner)]);
        }
        return slice(data ?? new Uint8Array(), start, length, 'an account');
    };
    const seedsOf = async (config: Uint8Array): Promise<Uint8Array[]> => {
        const seeds: Uint8Array[] = [];
        const at = (i: number) => slice(config, i, 1, 'its own entry')[0]!;
        for (let i = 0; i < config.length && config[i] !== 0;) {
            switch (config[i]) {
                case 1: // The bytes themselves.
                    seeds.push(slice(config, i + 2, at(i + 1), 'its own entry'));
                    i += 2 + at(i + 1);
                    break;
                case 2:
                    seeds.push(instructionData(at(i + 1), at(i + 2)));
                    i += 3;
                    break;
                case 3:
                    seeds.push(encodeAddress(key(at(i + 1))));
                    i += 2;
                    break;
                case 4:
                    seeds.push(await accountData(at(i + 1), at(i + 2), at(i + 3)));
                    i += 4;
                    break;
                default:
                    throw new HookError('it uses an unknown kind of seed');
            }
        }
        return seeds;
    };
    const addressOf = async (kind: number, config: Uint8Array): Promise<Address> => {
        if (kind === 0) {
            return decodeAddress(config);
        }
        if (kind === 1) {
            return derive(hook, await seedsOf(config));
        }
        if (kind === 2 && config[0] === 1) {
            return decodeAddress(instructionData(config[1]!, 32));
        }
        if (kind === 2 && config[0] === 2) {
            return decodeAddress(await accountData(config[1]!, config[2]!, 32));
        }
        if (kind >= 128) {
            return derive(key(kind - 128), await seedsOf(config));
        }
        throw new HookError('it uses an unknown kind of account');
    };

    const accounts: AccountMeta[] = [{ address: list, role: AccountRole.READONLY }];
    for (const entry of listEntries(listed)) {
        const address = await addressOf(entry[0]!, entry.subarray(1, 33));
        // Token-2022 never passes an entry as a signer, and passes one that is already among
        // the hook's accounts as writable only if it was writable there.
        const writable = entry[34] !== 0 && (!keys.includes(address) || writableKeys.has(address));
        if (writable) {
            writableKeys.add(address);
        }
        keys.push(address);
        accounts.push({ address, role: writable ? AccountRole.WRITABLE : AccountRole.READONLY });
    }
    return [...accounts, program];
}

/** Adds `accounts` to `into`, once per address; one is writable if any use needs it to be. */
export function mergeHookAccounts(into: AccountMeta[], accounts: readonly AccountMeta[]): void {
    for (const account of accounts) {
        const i = into.findIndex(({ address }) => address === account.address);
        if (i < 0) {
            into.push(account);
        } else if (account.role === AccountRole.WRITABLE) {
            into[i] = account;
        }
    }
}

/**
 * The accounts all of `transfers`, of a mint with this `hook`, need between them. `hook` is the
 * mint's `extensions.transferHook?.programId` from {@link decodeMint}; without one there are
 * none. Throws a {@link HookError} if the hook's list asks for something that can't be worked
 * out. Join two mints' accounts with {@link mergeHookAccounts}.
 */
export async function resolveHookAccounts(
    hook: Address | null | undefined,
    transfers: readonly HookTransfer[],
    read: ReadAccount,
): Promise<AccountMeta[]> {
    const accounts: AccountMeta[] = [];
    if (!hook) {
        return accounts;
    }
    for (const transfer of transfers) {
        mergeHookAccounts(accounts, await resolveTransfer(hook, transfer, read));
    }
    return accounts;
}

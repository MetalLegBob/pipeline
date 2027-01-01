import { AccountRole, getAddressDecoder, type Address } from '@solana/kit';
import { describe, expect, it } from 'vitest';

import * as sdk from '../src/index.js';

const key = (n: number): Address => getAddressDecoder().decode(new Uint8Array(32).fill(n));

describe('resolveHookAccounts', () => {
    const transfer: sdk.HookTransfer = {
        source: key(1),
        mint: key(2),
        destination: key(3),
        authority: key(4),
        destinationOwner: key(5),
    };

    it('needs nothing for a mint without a hook', async () => {
        const read = () => Promise.reject(new Error('nothing to read'));
        expect(await sdk.resolveHookAccounts(undefined, [transfer], read)).toEqual([]);
    });

    it('lists the hook alone when it publishes no account list', async () => {
        const accounts = await sdk.resolveHookAccounts(key(9), [transfer, transfer], async () => null);
        expect(accounts).toEqual([{ address: key(9), role: AccountRole.READONLY }]);
    });
});

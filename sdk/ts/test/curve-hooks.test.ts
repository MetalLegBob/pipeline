import { AccountRole, getAddressDecoder, type AccountMeta, type Address } from '@solana/kit';
import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

import * as sdk from '../src/index.js';
import { unhex } from './helpers.js';

const fixtures = JSON.parse(readFileSync(new URL('./curve-fixtures.json', import.meta.url), 'utf8'));
const curve: sdk.Curve = {
    ...sdk.decodeCurve(unhex(fixtures.curveAccount.hex))!,
    tokenProgram: sdk.TOKEN_2022_PROGRAM_ADDRESS,
};
const [curveAddress, holder, account] = [curve.tokenVault, curve.feeRecipient, curve.quoteVault];
const key = (n: number): Address => getAddressDecoder().decode(new Uint8Array(32).fill(n));

const calls: Record<string, (hookAccounts: readonly AccountMeta[]) => sdk.PipelineInstruction> = {
    fundCurve: (hookAccounts) =>
        sdk.fundCurve({ funder: holder, curve, curveAddress, funderToken: account, amount: 1n, hookAccounts }),
    cancelLaunch: (hookAccounts) => sdk.cancelLaunch({ curve, curveAddress, destination: account, hookAccounts }),
    claimCreatorFees: (hookAccounts) =>
        sdk.claimCreatorFees({ curve, curveAddress, destination: account, hookAccounts }),
    claimAllocation: (hookAccounts) => sdk.claimAllocation({ curve, curveAddress, destination: account, hookAccounts }),
    claimLeftover: (hookAccounts) => sdk.claimLeftover({ curve, curveAddress, destination: account, hookAccounts }),
    redeem: (hookAccounts) =>
        sdk.redeem({
            holder,
            curve,
            curveAddress,
            holderToken: account,
            destination: account,
            amount: 1n,
            hookAccounts,
        }),
};

describe('curve calls on a token with a transfer hook', () => {
    for (const [name, build] of Object.entries(calls)) {
        it(`${name} puts the hook's accounts last`, () => {
            const hooks = [1, 2, 3].map((n) => ({ address: key(n), role: AccountRole.READONLY }));
            const [plain, hooked] = [build([]), build(hooks)];
            expect(hooked.accounts).toEqual([...plain.accounts!, ...hooks]);
            expect(hooked.data).toEqual(plain.data);
        });
    }
});

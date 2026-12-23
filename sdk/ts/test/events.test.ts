import { getBase58Decoder } from '@solana/kit';
import { describe, expect, it } from 'vitest';

import {
    decodeEvent,
    swapEventKept,
    encodeEvent,
    extractEvents,
    extractEventsFromInnerInstructions,
    PIPELINE_PROGRAM_ADDRESS,
    TOKEN_PROGRAM_ADDRESS,
} from '../src/index.js';
import { fixtures, hex, key, toJson, unhex } from './helpers.js';

describe('events match Rust', () => {
    it('cover every event type', () => {
        expect(new Set(fixtures.events.map((e) => e.type)).size).toBe(7);
    });

    for (const [n, fixture] of fixtures.events.entries()) {
        it(`${fixture.type} #${n} decodes to the Rust value and re-encodes to the Rust bytes`, () => {
            const event = decodeEvent(unhex(fixture.hex));
            expect(event?.type).toBe(fixture.type);
            expect(toJson(event?.data)).toEqual(fixture.value);
            expect(hex(encodeEvent(event!))).toBe(fixture.hex);
        });
    }
});

describe('swap events from earlier routers', () => {
    // Each layout adds one 32-byte mint at the end; with and without an integrator.
    for (const [n, fixture] of fixtures.events.filter((e) => e.type === 'Swap').entries()) {
        const current = unhex(fixture.hex);
        const inputMint = fixture.value.inputMint;

        it(`#${n} decodes from before the integrator's fee mint`, () => {
            const event = decodeEvent(current.subarray(0, current.length - 32));
            expect(event?.type).toBe('Swap');
            expect(toJson(event?.data)).toEqual({ ...fixture.value, integratorFeeMint: inputMint });
        });

        it(`#${n} decodes from before Pipeline's fee mint`, () => {
            const event = decodeEvent(current.subarray(0, current.length - 64));
            expect(event?.type).toBe('Swap');
            expect(toJson(event?.data)).toEqual({
                ...fixture.value,
                feeMint: inputMint,
                integratorFeeMint: inputMint,
            });
        });
    }

    it('what the trader kept is net of the fees taken in the output', () => {
        const fixture = fixtures.events.find((e) => e.type === 'Swap')!;
        const decoded = decodeEvent(unhex(fixture.hex));
        const event = (decoded as Extract<typeof decoded, { type: 'Swap' }>).data;
        const { inputMint, outputMint } = event;
        const kept = (feeMint: typeof inputMint, integratorFeeMint: typeof inputMint) =>
            event.received - swapEventKept({ ...event, feeMint, integratorFeeMint });
        expect(kept(inputMint, inputMint)).toBe(0n);
        expect(kept(outputMint, inputMint)).toBe(event.pipelineFee);
        expect(kept(inputMint, outputMint)).toBe(event.integratorFee);
        expect(kept(outputMint, outputMint)).toBe(event.pipelineFee + event.integratorFee);
    });
});

describe('decodeEvent rejects other data', () => {
    const swap = unhex(fixtures.events[0]!.hex);

    it('without the event tag', () => {
        expect(decodeEvent(swap.subarray(1))).toBeNull();
        expect(decodeEvent(new Uint8Array())).toBeNull();
    });

    it('with an unknown discriminator', () => {
        const unknown = Uint8Array.from(swap);
        unknown[8]! ^= 0xff;
        expect(decodeEvent(unknown)).toBeNull();
    });

    it('with trailing or missing bytes', () => {
        expect(decodeEvent(new Uint8Array([...swap, 0]))).toBeNull();
        expect(decodeEvent(swap.subarray(0, swap.length - 1))).toBeNull();
    });
});

describe('extracting events from transactions', () => {
    const swap = unhex(fixtures.events[0]!.hex);
    const swept = unhex(fixtures.events.find((e) => e.type === 'FeesSwept')!.hex);

    it('keeps only router event instructions, in order', () => {
        const events = extractEvents([
            { programAddress: PIPELINE_PROGRAM_ADDRESS, data: swap },
            // Same bytes from another program are not router events.
            { programAddress: TOKEN_PROGRAM_ADDRESS, data: swap },
            // A router instruction that is not an event.
            { programAddress: PIPELINE_PROGRAM_ADDRESS, data: new Uint8Array([1, 2, 3]) },
            { programAddress: PIPELINE_PROGRAM_ADDRESS, data: swept },
        ]);
        expect(events.map((e) => e.type)).toEqual(['Swap', 'FeesSwept']);
    });

    it('resolves program indices and base58 data from getTransaction', () => {
        const base58 = getBase58Decoder();
        const accountKeys = [key(30), PIPELINE_PROGRAM_ADDRESS, TOKEN_PROGRAM_ADDRESS];
        const events = extractEventsFromInnerInstructions(accountKeys, [
            {
                instructions: [
                    { programIdIndex: 2, data: base58.decode(swap) },
                    { programIdIndex: 1, data: base58.decode(swap) },
                ],
            },
            { instructions: [{ programIdIndex: 1, data: swept }] },
        ]);
        expect(events.map((e) => e.type)).toEqual(['Swap', 'FeesSwept']);
        expect(events[0]!.data).toMatchObject({ trader: key(30), netSent: 1_000_000n });
    });

    it('rejects a program index outside the account keys', () => {
        expect(() =>
            extractEventsFromInnerInstructions([key(1)], [{ instructions: [{ programIdIndex: 1, data: '' }] }]),
        ).toThrow(RangeError);
    });
});

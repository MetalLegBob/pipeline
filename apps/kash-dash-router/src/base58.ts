// Strict canonical Base58 codec for Solana 32-byte pubkeys and 64-byte Ed25519 signatures.
// License: Apache-2.0. Author: @staccoverflow (staccDOTsol).

const ALPHABET = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
const ALPHABET_MAP = new Map<string, number>();
for (let i = 0; i < ALPHABET.length; i += 1) {
    ALPHABET_MAP.set(ALPHABET[i]!, i);
}

export function decodeBase58(input: string, maxLen = 128): Uint8Array | null {
    if (typeof input !== 'string' || input.length === 0 || input.length > maxLen) {
        return null;
    }
    let zeros = 0;
    while (zeros < input.length && input[zeros] === '1') {
        zeros += 1;
    }
    const bytes: number[] = [];
    for (let i = zeros; i < input.length; i += 1) {
        const val = ALPHABET_MAP.get(input[i]!);
        if (val === undefined) return null;
        let carry = val;
        for (let j = 0; j < bytes.length; j += 1) {
            carry += bytes[j]! * 58;
            bytes[j] = carry & 0xff;
            carry >>= 8;
        }
        while (carry > 0) {
            bytes.push(carry & 0xff);
            carry >>= 8;
        }
    }
    const out = new Uint8Array(zeros + bytes.length);
    for (let i = 0; i < bytes.length; i += 1) {
        out[out.length - 1 - i] = bytes[i]!;
    }
    return out;
}

export function encodeBase58(bytes: Uint8Array): string {
    let zeros = 0;
    while (zeros < bytes.length && bytes[zeros] === 0) {
        zeros += 1;
    }
    const digits: number[] = [];
    for (let i = zeros; i < bytes.length; i += 1) {
        let carry = bytes[i]!;
        for (let j = 0; j < digits.length; j += 1) {
            carry += digits[j]! << 8;
            digits[j] = carry % 58;
            carry = (carry / 58) | 0;
        }
        while (carry > 0) {
            digits.push(carry % 58);
            carry = (carry / 58) | 0;
        }
    }
    let out = '1'.repeat(zeros);
    for (let i = digits.length - 1; i >= 0; i -= 1) {
        out += ALPHABET[digits[i]!]!;
    }
    return out;
}

export function isValidSolanaPubkey(value: string): boolean {
    const raw = decodeBase58(value, 44);
    return raw !== null && raw.length === 32 && encodeBase58(raw) === value;
}

export function decodeBase58Bytes(value: string, expectedLen: number): Uint8Array | null {
    const maxChars = Math.ceil(expectedLen * 1.4) + 2;
    const raw = decodeBase58(value, maxChars);
    if (raw === null || raw.length !== expectedLen) return null;
    if (encodeBase58(raw) !== value) return null;
    return raw;
}

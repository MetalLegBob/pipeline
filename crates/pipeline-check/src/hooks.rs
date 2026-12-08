//! Transfer-hook accounts for the checks' swaps and cloning, resolved with
//! [`pipeline_client::hooks`], the resolver the hosted API and integrators use, so the
//! checks build the same transactions they do.
//!
//! Checks run on untrusted mints, and a hook's extra-account-meta list can name any
//! accounts, so resolving reads at most [`MAX_HOOK_FETCHES`] accounts per call (as the
//! hosted API does) and keeps only the first [`hooks::ACCOUNT_DATA_READ_LIMIT`] bytes of
//! each (all a list can read), except the validation account. PDAs are derived once per
//! call however many times resolving starts again for an account it needs.

use std::collections::HashSet;

use pipeline_client::hooks::{self, AccountCache, HookError, HookTransfer, PdaCache};
use pipeline_client::{AccountMeta, Pubkey};

/// The most accounts one resolution reads, the same as the hosted API's limit. Every
/// account a list reads is one the hook is passed, and a transaction holds at most 64.
pub const MAX_HOOK_FETCHES: usize = 64;

/// The account holding a mint's extra-account-meta list.
pub fn validation_address(hook_program: &Pubkey, mint: &Pubkey) -> Pubkey {
    hooks::validation_address(mint, hook_program)
}

/// The hook accounts for all of `transfers` (of mints using `hook_program`), merged.
/// `account` returns an account's data, or `None` if it doesn't exist; it is called once
/// per account the list reads, at most [`MAX_HOOK_FETCHES`] times.
pub fn resolve_all(
    hook_program: &Pubkey,
    transfers: &[HookTransfer],
    account: impl FnMut(&Pubkey) -> Result<Option<Vec<u8>>, String>,
) -> Result<Vec<AccountMeta>, String> {
    resolve_all_with(hook_program, transfers, account, &mut PdaCache::new())
}

/// [`resolve_all`], deriving PDAs into `pdas`.
fn resolve_all_with(
    hook_program: &Pubkey,
    transfers: &[HookTransfer],
    mut account: impl FnMut(&Pubkey) -> Result<Option<Vec<u8>>, String>,
    pdas: &mut PdaCache,
) -> Result<Vec<AccountMeta>, String> {
    let validation: HashSet<Pubkey> = transfers
        .iter()
        .map(|t| hooks::validation_address(&t.mint, hook_program))
        .collect();
    let mut cache = AccountCache::new();
    let mut fetches = 0;
    loop {
        match hooks::resolve_all_cached(hook_program, transfers, &cache, pdas) {
            Ok(metas) => return Ok(metas),
            Err(HookError::NeedAccount(key)) => {
                fetches += 1;
                if fetches > MAX_HOOK_FETCHES {
                    return Err(format!(
                        "the transfer hook's accounts need more than {MAX_HOOK_FETCHES} accounts read"
                    ));
                }
                let mut data = account(&key)?;
                if !validation.contains(&key) {
                    if let Some(data) = data.as_mut() {
                        data.truncate(hooks::ACCOUNT_DATA_READ_LIMIT);
                    }
                }
                cache.insert(key, data);
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashMap;

    const ENTRY_LEN: usize = 35;

    fn key(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    fn list(entries: &[[u8; ENTRY_LEN]]) -> Vec<u8> {
        let mut data = hooks::EXECUTE_DISCRIMINATOR.to_vec();
        data.extend_from_slice(&((4 + ENTRY_LEN * entries.len()) as u32).to_le_bytes());
        data.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for entry in entries {
            data.extend_from_slice(entry);
        }
        data
    }

    fn entry(kind: u8, config: &[u8], writable: bool) -> [u8; ENTRY_LEN] {
        let mut entry = [0u8; ENTRY_LEN];
        entry[0] = kind;
        entry[1..1 + config.len()].copy_from_slice(config);
        entry[34] = writable as u8;
        entry
    }

    fn transfer() -> HookTransfer {
        HookTransfer {
            source: key(1),
            mint: key(2),
            destination: key(3),
            authority: key(4),
            amount: 42,
        }
    }

    /// Resolves `entries` for the test transfer, with `others` as the other accounts.
    fn resolve_list(
        entries: &[[u8; ENTRY_LEN]],
        others: &[(Pubkey, Vec<u8>)],
    ) -> Result<Vec<AccountMeta>, String> {
        let hook = key(9);
        let mut accounts: HashMap<Pubkey, Vec<u8>> = others.iter().cloned().collect();
        accounts.insert(validation_address(&hook, &key(2)), list(entries));
        resolve_all(&hook, &[transfer()], |k| Ok(accounts.get(k).cloned()))
    }

    /// The checks resolve exactly what the client's resolver does, given whole accounts.
    #[test]
    fn agrees_with_the_client_resolver() {
        let hook = key(9);
        let fixed = key(42);
        let mut stored = vec![9u8; 4];
        stored.extend_from_slice(key(77).as_ref());
        let mut pda_seeds = vec![1u8, 7];
        pda_seeds.extend_from_slice(b"counter");
        pda_seeds.extend_from_slice(&[3, 3, 2, 8, 1]);
        let entries = [
            entry(0, fixed.as_ref(), false),
            entry(1, &pda_seeds, true),
            entry(128 + 5, &[3, 1], false),
            entry(2, &[2, 5, 4], false),
        ];
        let others = vec![(fixed, stored)];
        let ours = resolve_list(&entries, &others).unwrap();

        let mut cache =
            AccountCache::from([(validation_address(&hook, &key(2)), Some(list(&entries)))]);
        let theirs = loop {
            match hooks::resolve_all(&hook, &[transfer()], &cache) {
                Err(HookError::NeedAccount(k)) => {
                    let data = others.iter().find(|(a, _)| *a == k).map(|(_, d)| d.clone());
                    cache.insert(k, data);
                }
                result => break result.unwrap(),
            }
        };
        assert_eq!(ours, theirs);
        let counter = Pubkey::find_program_address(&[b"counter", key(4).as_ref(), &[42]], &hook).0;
        assert_eq!(
            ours.iter().map(|m| m.pubkey).collect::<Vec<_>>(),
            vec![
                validation_address(&hook, &key(2)),
                fixed,
                counter,
                Pubkey::find_program_address(&[key(2).as_ref()], &fixed).0,
                key(77),
                hook,
            ]
        );
    }

    /// Only the first 512 bytes of an account are kept, which is all a list can read: a
    /// seed at the far end of what a valid seed can reach, in a large account, resolves.
    #[test]
    fn large_accounts_are_read_as_their_prefix() {
        let big = key(50);
        let mut data = vec![0u8; 1 << 20];
        data[255..287].fill(3);
        let entries = [
            entry(0, big.as_ref(), false),
            // 32 bytes of account 5 (the big one) from offset 255.
            entry(1, &[4, 5, 255, 32], false),
        ];
        let metas = resolve_list(&entries, &[(big, data)]).unwrap();
        assert_eq!(
            metas[2].pubkey,
            Pubkey::find_program_address(&[&[3u8; 32]], &key(9)).0
        );
    }

    /// A list that keeps naming new accounts to read stops after the fetch limit.
    #[test]
    fn reads_are_capped() {
        // Each entry is a PDA seeded by the data of the one before (the source, for the
        // first), and every account holds its own address, so each names a new account.
        let entries: Vec<[u8; ENTRY_LEN]> = (0..100u8)
            .map(|i| entry(1, &[4, if i == 0 { 0 } else { 4 + i }, 0, 32], false))
            .collect();
        let mut reads = 0;
        let hook = key(9);
        let validation = validation_address(&hook, &key(2));
        let data = list(&entries);
        let result = resolve_all(&hook, &[transfer()], |k| {
            reads += 1;
            Ok(Some(if *k == validation {
                data.clone()
            } else {
                k.to_bytes().to_vec()
            }))
        });
        assert_eq!(
            result.unwrap_err(),
            "the transfer hook's accounts need more than 64 accounts read"
        );
        assert_eq!(reads, MAX_HOOK_FETCHES);
    }

    /// Each PDA is derived once however many times resolving starts again: 60 chained
    /// PDAs for three transfers take 60 reads and 60 derivations, not thousands.
    #[test]
    fn work_is_bounded_by_the_accounts_read() {
        let entries: Vec<[u8; ENTRY_LEN]> = (0..60u8)
            .map(|i| {
                entry(
                    1,
                    &[1, 1, i, 4, if i == 0 { 1 } else { 4 + i }, 0, 32],
                    false,
                )
            })
            .collect();
        let hook = key(9);
        let validation = validation_address(&hook, &key(2));
        let data = list(&entries);
        let transfers = [
            transfer(),
            HookTransfer {
                amount: 1,
                ..transfer()
            },
            HookTransfer {
                amount: 2,
                ..transfer()
            },
        ];
        let mut reads = 0;
        let mut pdas = PdaCache::new();
        let metas = resolve_all_with(
            &hook,
            &transfers,
            |k| {
                reads += 1;
                Ok(Some(if *k == validation {
                    data.clone()
                } else {
                    k.to_bytes().to_vec()
                }))
            },
            &mut pdas,
        )
        .unwrap();
        // The validation account, the mint (account 1, read by the first seed) and 59
        // entries read by the next ones.
        assert_eq!(reads, 61);
        assert_eq!(pdas.derivations(), 60);
        assert_eq!(metas.len(), 62);
    }

    /// The runtime derives a PDA from at most 15 seeds of at most 32 bytes; a list asking
    /// for more is an error.
    #[test]
    fn over_limit_pda_seeds_are_errors() {
        let destination = (key(3), vec![5u8; 165]);
        assert_eq!(
            resolve_list(&[entry(1, &[3u8, 0].repeat(16), false)], &[]).unwrap_err(),
            "transfer-hook extra account 0 can't be resolved: more than 15 PDA seeds"
        );
        assert_eq!(
            resolve_list(
                &[entry(1, &[4, 2, 0, 33], false)],
                std::slice::from_ref(&destination)
            )
            .unwrap_err(),
            "transfer-hook extra account 0 can't be resolved: PDA seed longer than 32 bytes"
        );
        assert!(resolve_list(&[entry(1, &[3u8, 0].repeat(15), false)], &[]).is_ok());
        assert!(resolve_list(&[entry(1, &[4, 2, 0, 32], false)], &[destination]).is_ok());
    }

    #[test]
    fn missing_list_needs_only_the_program() {
        let hook = key(9);
        assert_eq!(
            resolve_all(&hook, &[transfer()], |_| Ok(None)),
            Ok(vec![AccountMeta::new_readonly(hook, false)])
        );
    }

    proptest! {
        /// Whatever the hook's list says and whatever the accounts it reads hold,
        /// resolving returns accounts or an error and never panics.
        #[test]
        fn resolve_never_panics(
            entries in proptest::collection::vec(
                (any::<u8>(), proptest::collection::vec(0u8..12, 0..=32), any::<bool>()),
                0..12,
            ),
            accounts in proptest::collection::vec(
                proptest::option::of(proptest::collection::vec(any::<u8>(), 0..700)),
                1..6,
            ),
            amount in any::<u64>(),
        ) {
            let hook = key(9);
            let entries: Vec<[u8; ENTRY_LEN]> = entries
                .iter()
                .map(|(kind, config, signer)| {
                    let mut raw = entry(*kind % 4 + (*kind >= 192) as u8 * 128, config, true);
                    raw[33] = *signer as u8;
                    raw
                })
                .collect();
            let validation = validation_address(&hook, &key(2));
            let data = list(&entries);
            let transfer = HookTransfer { amount, ..transfer() };
            let result = resolve_all(&hook, &[transfer], |k| {
                Ok(if *k == validation {
                    Some(data.clone())
                } else {
                    accounts[k.as_ref()[0] as usize % accounts.len()].clone()
                })
            });
            if let Ok(metas) = result {
                prop_assert!(!metas.is_empty());
            }
        }
    }
}

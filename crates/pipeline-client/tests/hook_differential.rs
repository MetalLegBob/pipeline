//! `hooks::resolve` against `spl-tlv-account-resolution`, the library Token-2022 resolves
//! transfer-hook accounts with on chain. Random extra-account-meta lists, in random TLV
//! containers, are resolved both ways; the two must agree on whether the validation
//! account is passed, on every address and its writability, and on which lists can't be
//! resolved at all.
//!
//! The SPL side follows Token-2022's on-chain path (`add_extra_accounts_for_execute_cpi`
//! in `spl-transfer-hook-interface`, then `add_to_cpi_instruction`):
//! - without a validation account, or with nothing at its address, the hook is called
//!   with only the transfer's accounts;
//! - every account has data (an account that doesn't exist has none);
//! - the hook's Execute call starts with the transfer's four accounts and the validation
//!   account, all read-only and unsigned, and each resolved entry is lowered to the
//!   privileges its address already has there and made unsigned
//!   (`de_escalate_account_meta` of `spl-tlv-account-resolution` 0.11, the version this
//!   crate tests against, copied below) before it is added. Earlier versions kept the
//!   signer flag of an entry whose address wasn't there yet, and the transfer then failed
//!   for want of a signature; the resolver passes such an entry unsigned, which works
//!   with 0.11 and fails the same way with the earlier versions.
//!
//! Off chain the library's PDA derivation panics on seeds the runtime refuses (where
//! Token-2022's transfer fails), so a panic counts as an error.

use pipeline_client::hooks::{self, AccountCache, HookError, HookTransfer};
use pipeline_client::Pubkey;
use proptest::prelude::*;
use solana_pubkey_v3::Pubkey as SplPubkey;
use spl_discriminator::{ArrayDiscriminator, SplDiscriminate};
use spl_tlv_account_resolution::state::ExtraAccountMetaList;
use spl_type_length_value::state::TlvStateBorrowed;

struct Execute;

impl SplDiscriminate for Execute {
    const SPL_DISCRIMINATOR: ArrayDiscriminator =
        ArrayDiscriminator::new(hooks::EXECUTE_DISCRIMINATOR);
}

fn key(byte: u8) -> Pubkey {
    Pubkey::new_from_array([byte; 32])
}

fn spl_key(key: &Pubkey) -> SplPubkey {
    SplPubkey::new_from_array(key.to_bytes())
}

/// One packed seed, with indexes near the accounts a transfer has.
fn arb_seed() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        (0u8..12).prop_map(|n| [vec![1, n], vec![7; n as usize]].concat()),
        (0u8..18, 0u8..18).prop_map(|(offset, length)| vec![2, offset, length]),
        (0u8..10).prop_map(|index| vec![3, index]),
        (0u8..10, 0u8..255, 0u8..40)
            .prop_map(|(index, offset, length)| vec![4, index, offset, length]),
    ]
}

/// A 35-byte entry: type, config, signer, writable. Signers are mostly fixed addresses
/// of the transfer's own accounts, which Token-2022 accepts.
fn arb_entry() -> impl Strategy<Value = Vec<u8>> {
    let kind = prop_oneof![
        Just(0u8),
        Just(1),
        Just(1),
        Just(2),
        128u8..=136,
        any::<u8>()
    ];
    let config = prop_oneof![
        proptest::collection::vec(arb_seed(), 0..5).prop_map(|seeds| seeds.concat()),
        proptest::collection::vec(any::<u8>(), 0..=32),
        (prop_oneof![Just(1u8), Just(2)], 0u8..12, any::<u8>()).prop_map(|(a, b, c)| vec![a, b, c]),
        (1u8..=5).prop_map(|b| vec![b; 32]),
    ];
    (kind, config, proptest::bool::weighted(0.1), any::<bool>()).prop_map(
        |(kind, mut config, signer, writable)| {
            config.truncate(32);
            let mut raw = vec![kind];
            let mut padded = [0u8; 32];
            padded[..config.len()].copy_from_slice(&config);
            raw.extend_from_slice(&padded);
            raw.push(signer as u8);
            raw.push(writable as u8);
            raw
        },
    )
}

/// TLV data holding an Execute entry: sometimes after another entry, with a count that
/// may not match, trailing bytes in the value, and padding or garbage after it.
fn arb_validation_data() -> impl Strategy<Value = Vec<u8>> {
    (
        proptest::collection::vec(arb_entry(), 0..6),
        proptest::option::weighted(0.1, 0u32..10),
        proptest::option::weighted(0.1, proptest::collection::vec(any::<u8>(), 1..40)),
        proptest::option::weighted(0.2, proptest::collection::vec(any::<u8>(), 0..20)),
        prop_oneof![
            4 => Just(vec![]),
            1 => proptest::collection::vec(Just(0u8), 1..20),
            1 => proptest::collection::vec(any::<u8>(), 1..20),
        ],
    )
        .prop_map(|(entries, count, trailing, before, after)| {
            let mut value = count.unwrap_or(entries.len() as u32).to_le_bytes().to_vec();
            for entry in &entries {
                value.extend_from_slice(entry);
            }
            value.extend(trailing.unwrap_or_default());
            let mut data = vec![];
            if let Some(other) = before {
                data.extend_from_slice(&[7u8; 8]);
                data.extend_from_slice(&(other.len() as u32).to_le_bytes());
                data.extend_from_slice(&other);
            }
            data.extend_from_slice(&hooks::EXECUTE_DISCRIMINATOR);
            data.extend_from_slice(&(value.len() as u32).to_le_bytes());
            data.extend_from_slice(&value);
            data.extend_from_slice(&after);
            data
        })
}

/// `de_escalate_account_meta` from `spl-tlv-account-resolution` 0.11: an account already
/// in the instruction is no more writable than it is there, and every account is passed
/// unsigned. As (key, signer, writable).
fn de_escalate(meta: &mut (SplPubkey, bool, bool), metas: &[(SplPubkey, bool, bool)]) {
    let highest = metas
        .iter()
        .filter(|m| m.0 == meta.0)
        .map(|m| m.2)
        .reduce(|a, b| a || b);
    if let Some(is_writable) = highest {
        if !is_writable && is_writable != meta.2 {
            meta.2 = false;
        }
    }
    meta.1 = false;
}

/// What Token-2022 passes the hook beyond the transfer's accounts: whether it passes the
/// validation account, and each entry's address and writability; or an error.
fn token_2022_resolve(
    hook: &Pubkey,
    transfer: &HookTransfer,
    validation: &Pubkey,
    validation_data: Option<&[u8]>,
    data_of: &dyn Fn(&Pubkey) -> Vec<u8>,
) -> Result<(bool, Vec<(Pubkey, bool)>), String> {
    // The client passes no validation account when there is nothing at its address.
    let Some(validation_data) = validation_data.filter(|data| !data.is_empty()) else {
        return Ok((false, vec![]));
    };
    let state = TlvStateBorrowed::unpack(validation_data).map_err(|e| e.to_string())?;
    let list = ExtraAccountMetaList::unpack_with_tlv_state::<Execute>(&state)
        .map_err(|e| e.to_string())?;
    let mut instruction_data = hooks::EXECUTE_DISCRIMINATOR.to_vec();
    instruction_data.extend_from_slice(&transfer.amount.to_le_bytes());
    let fixed = [
        transfer.source,
        transfer.mint,
        transfer.destination,
        transfer.authority,
        *validation,
    ];
    let mut accounts: Vec<(SplPubkey, Vec<u8>)> =
        fixed.iter().map(|k| (spl_key(k), data_of(k))).collect();
    let mut metas: Vec<(SplPubkey, bool, bool)> =
        fixed.iter().map(|k| (spl_key(k), false, false)).collect();
    for meta in list.iter() {
        let account = meta
            .resolve(&instruction_data, &spl_key(hook), |index| {
                accounts
                    .get(index)
                    .map(|(key, data)| (key, Some(data.as_slice())))
            })
            .map_err(|e| e.to_string())?;
        let mut meta = (account.pubkey, account.is_signer, account.is_writable);
        de_escalate(&mut meta, &metas);
        let address = Pubkey::new_from_array(meta.0.to_bytes());
        accounts.push((meta.0, data_of(&address)));
        metas.push(meta);
    }
    Ok((
        true,
        metas[fixed.len()..]
            .iter()
            .map(|m| (Pubkey::new_from_array(m.0.to_bytes()), m.2))
            .collect(),
    ))
}

/// The resolver's answer in the same terms, fetching accounts from `data_of` (`None`
/// where it is `None`).
fn client_resolve(
    hook: &Pubkey,
    transfer: &HookTransfer,
    data_of: &dyn Fn(&Pubkey) -> Option<Vec<u8>>,
) -> Result<(bool, Vec<(Pubkey, bool)>), HookError> {
    let validation = hooks::validation_address(&transfer.mint, hook);
    let mut cache = AccountCache::new();
    loop {
        match hooks::resolve(hook, transfer, &cache) {
            Err(HookError::NeedAccount(key)) => {
                cache.insert(key, data_of(&key));
            }
            Err(error) => return Err(error),
            // The validation account first if it is passed, the hook program last.
            Ok(metas) => {
                let passes_validation = metas[0].pubkey == validation;
                let entries = if passes_validation {
                    &metas[1..metas.len() - 1]
                } else {
                    &[]
                };
                return Ok((
                    passes_validation,
                    entries.iter().map(|m| (m.pubkey, m.is_writable)).collect(),
                ));
            }
        }
    }
}

/// Keeps the library's expected PDA panics out of the test output.
fn quiet_pda_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let pda = info
                .location()
                .is_some_and(|l| l.file().contains("solana-address"));
            if !pda {
                default(info);
            }
        }));
    });
}

proptest! {
    // 4,096 cases by default; set PROPTEST_CASES for a longer run.
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(4096)
    ))]

    #[test]
    fn resolves_as_token_2022_does(
        validation_data in prop_oneof![
            8 => arb_validation_data().prop_map(Some),
            1 => Just(None),
            1 => Just(Some(vec![])),
        ],
        pool in proptest::collection::vec(
            proptest::option::weighted(0.9, proptest::collection::vec(any::<u8>(), 0..700)),
            1..5,
        ),
        amount in any::<u64>(),
    ) {
        quiet_pda_panics();
        let hook = key(9);
        let transfer = HookTransfer {
            source: key(1),
            mint: key(2),
            destination: key(3),
            authority: key(4),
            amount,
        };
        let validation = hooks::validation_address(&transfer.mint, &hook);
        // Any other account is one of the pool's, picked by its first byte; `None` is an
        // account that doesn't exist.
        let account = |k: &Pubkey| -> Option<Vec<u8>> {
            if *k == validation {
                validation_data.clone()
            } else {
                pool[k.as_ref()[0] as usize % pool.len()].clone()
            }
        };
        let spl = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            token_2022_resolve(&hook, &transfer, &validation, validation_data.as_deref(), &|k| {
                account(k).unwrap_or_default()
            })
        }))
        .unwrap_or_else(|_| Err("panicked".into()));
        let client = client_resolve(&hook, &transfer, &account);
        match (&client, &spl) {
            (Ok(got), Ok(expected)) => prop_assert_eq!(got, expected),
            (Err(_), Err(_)) => {}
            _ => prop_assert!(false, "client {:?}, Token-2022 {:?}", client, spl),
        }
        // Reading only the first `ACCOUNT_DATA_READ_LIMIT` bytes of every account but the
        // validation account gives the same answer.
        let prefix = |k: &Pubkey| {
            account(k).map(|mut data| {
                if *k != validation {
                    data.truncate(hooks::ACCOUNT_DATA_READ_LIMIT);
                }
                data
            })
        };
        prop_assert_eq!(client_resolve(&hook, &transfer, &prefix), client);
    }
}

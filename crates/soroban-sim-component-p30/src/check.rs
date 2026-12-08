//! The WIT `check-authorization` export: a typed mapping onto
//! [`soroban_sim_core::check_authorization`].

use soroban_env_host::xdr::{LedgerKey, Limits, ReadXdr, TransactionEnvelope, WriteXdr};
use soroban_sim_core as core;

use crate::{ledger_entry_from_wit, CheckOutcome, CheckRequest};

pub(crate) fn check_authorization(request: CheckRequest) -> anyhow::Result<CheckOutcome> {
    let transaction = TransactionEnvelope::from_xdr(request.transaction_xdr, Limits::none())
        .map_err(|e| anyhow::anyhow!("transaction-xdr is not a TransactionEnvelope: {e}"))?;
    let ledger = request.ledger;
    let entries = ledger.entries.into_iter().map(ledger_entry_from_wit).collect::<anyhow::Result<Vec<_>>>()?;
    let absent_keys = ledger
        .known_absent_keys
        .into_iter()
        .map(|key| LedgerKey::from_xdr(key, Limits::none()).map_err(anyhow::Error::from))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let outcome = core::check_authorization(core::CheckRequest {
        network_passphrase: request.network_passphrase,
        transaction,
        ledger: core::CheckLedger {
            protocol_version: ledger.protocol_version,
            sequence_number: ledger.sequence_number,
            close_time: ledger.close_time,
            base_reserve: ledger.base_reserve,
            entries,
            absent_keys,
        },
    })?;
    Ok(match outcome {
        core::CheckOutcome::Accepted => CheckOutcome::Accepted,
        core::CheckOutcome::Refused(reason) => CheckOutcome::Refused(reason),
        core::CheckOutcome::NeedsState(keys) => CheckOutcome::NeedsState(
            keys.iter().map(|k| k.to_xdr(Limits::none()).map_err(anyhow::Error::from)).collect::<anyhow::Result<_>>()?,
        ),
    })
}

#[cfg(test)]
mod tests {
    //! An account in the shape of a Nido ownership proof: a smart account
    //! whose passkey (a WebAuthn `External` signer, checked by a verifier
    //! contract) authorizes the account's own `execute` of a call on a
    //! do-nothing target. The ledger is built entry by entry, so every test
    //! states exactly what the check is given.

    use super::*;
    use crate::{CheckLedger, LedgerEntry};
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use soroban_env_host::xdr::{
        ContractDataDurability, FeeBumpTransaction, FeeBumpTransactionEnvelope, FeeBumpTransactionExt,
        FeeBumpTransactionInnerTx, HostFunction, InvokeContractArgs, InvokeHostFunctionOp, LedgerEntry as XdrLedgerEntry,
        LedgerEntryData, Memo, MuxedAccount, Operation, OperationBody, Preconditions, ScBytes, ScMap,
        ScMapEntry, ScNonceKey, ScSymbol, ScVal, ScVec, SequenceNumber, SorobanAddressCredentials,
        SorobanAuthorizationEntry, SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanCredentials,
        Transaction, TransactionExt, TransactionV1Envelope, Uint256,
    };
    use soroban_sim_core::session::{
        network_id, sign_auth_entry, AuthSigner, Ed25519Key, ExternalKey, OzDigest, OzSigner, Secp256r1Key,
        ADDR_OZ_V1_DOMAIN,
    };
    use soroban_sim_core::{contract_address, contract_code_entry, contract_data_key, contract_instance_entry, contract_instance_key};

    const PASSPHRASE: &str = "soroban-sim check tests ; 2026";
    const LEDGER: u32 = 10_000_000;
    const ACCOUNT: [u8; 32] = [0xA1; 32];
    const OTHER_ACCOUNT: [u8; 32] = [0xA2; 32];
    const VERIFIER: [u8; 32] = [0xB1; 32];
    /// The do-nothing target: on no network, so the caller supplies it.
    const TARGET: [u8; 32] = [0xC1; 32];
    const NONCE: i64 = 42;
    const WEBAUTHN_VERIFIER: u32 = 2;
    const ADDR_OZ_V1: u32 = 1;

    fn wasm(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/fixtures/contracts/{name}.wasm", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn sym(s: &str) -> ScVal {
        ScVal::Symbol(ScSymbol(s.try_into().unwrap()))
    }

    fn vec(v: Vec<ScVal>) -> ScVal {
        ScVal::Vec(Some(ScVec(v.try_into().unwrap())))
    }

    /// Instance storage, sorted by key as the host requires.
    fn storage(mut pairs: Vec<(ScVal, ScVal)>) -> ScMap {
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        ScMap(pairs.into_iter().map(|(key, val)| ScMapEntry { key, val }).collect::<Vec<_>>().try_into().unwrap())
    }

    fn passkey() -> ExternalKey {
        ExternalKey::WebAuthn { key: Secp256r1Key::throwaway("passkey"), credential_id: b"credential".to_vec() }
    }

    fn signer(key: ExternalKey) -> AuthSigner {
        AuthSigner::OzSmartAccount {
            rule_ids: vec![0],
            digest: OzDigest::AddressBound { domain: ADDR_OZ_V1_DOMAIN.to_vec() },
            signers: vec![OzSigner::External { verifier: contract_address(VERIFIER), key }],
        }
    }

    /// The smart account's constructor storage: `[External(verifier, key)]`,
    /// the `addr_oz_v1` digest, no expiry.
    fn account_storage(key: &ExternalKey) -> ScMap {
        let registered = vec(vec![sym("External"), ScVal::Address(contract_address(VERIFIER)), ScVal::Bytes(ScBytes(key.key_data().try_into().unwrap()))]);
        storage(vec![
            (vec(vec![sym("Signers")]), vec(vec![registered])),
            (vec(vec![sym("Scheme")]), ScVal::U32(ADDR_OZ_V1)),
            (vec(vec![sym("ValidUntil")]), ScVal::U32(0)),
        ])
    }

    fn present(entry: XdrLedgerEntry) -> LedgerEntry {
        let live_until = matches!(entry.data, LedgerEntryData::ContractCode(_) | LedgerEntryData::ContractData(_)).then_some(LEDGER + 100_000);
        LedgerEntry { entry_xdr: entry.to_xdr(Limits::none()).unwrap(), live_until_ledger: live_until }
    }

    /// Real testnet network settings, from the committed parity capture.
    fn settings() -> Vec<LedgerEntry> {
        let json: serde_json::Value = serde_json::from_str(include_str!("../fixtures/parity/native-sac-transfer.json")).unwrap();
        json["snapshot"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| {
                let entry = XdrLedgerEntry::from_xdr(B64.decode(e["entryXdr"].as_str().unwrap()).unwrap(), Limits::none()).unwrap();
                matches!(entry.data, LedgerEntryData::ConfigSetting(_)).then(|| present(entry))
            })
            .collect()
    }

    fn nonce_key(account: [u8; 32]) -> Vec<u8> {
        contract_data_key(account, ScVal::LedgerKeyNonce(ScNonceKey { nonce: NONCE }), ContractDataDurability::Temporary)
            .to_xdr(Limits::none())
            .unwrap()
    }

    /// Everything the self-execute call reads: settings, the account (and a
    /// second account with the same passkey), its verifier, the target, and
    /// the proof's nonce proven unused.
    fn ledger() -> CheckLedger {
        let (account, verifier, target) = (wasm("smart_account"), wasm("verifier"), wasm("add_i32"));
        let mut entries = settings();
        for code in [&account, &verifier, &target] {
            entries.push(present(contract_code_entry(code).unwrap()));
        }
        for id in [ACCOUNT, OTHER_ACCOUNT] {
            entries.push(present(contract_instance_entry(id, &account, Some(account_storage(&passkey()))).unwrap()));
        }
        entries.push(present(contract_instance_entry(VERIFIER, &verifier, Some(storage(vec![(sym("KIND"), ScVal::U32(WEBAUTHN_VERIFIER))]))).unwrap()));
        entries.push(present(contract_instance_entry(TARGET, &target, None).unwrap()));
        CheckLedger {
            protocol_version: soroban_env_host::meta::INTERFACE_VERSION.protocol,
            sequence_number: LEDGER,
            close_time: 1_790_000_000,
            base_reserve: 5_000_000,
            entries,
            known_absent_keys: vec![nonce_key(ACCOUNT), nonce_key(OTHER_ACCOUNT)],
        }
    }

    /// `account.execute(target, "add", [1, 2])`.
    fn execute(account: [u8; 32]) -> InvokeContractArgs {
        InvokeContractArgs {
            contract_address: contract_address(account),
            function_name: ScSymbol("execute".try_into().unwrap()),
            args: vec![ScVal::Address(contract_address(TARGET)), sym("add"), vec(vec![ScVal::I32(1), ScVal::I32(2)])].try_into().unwrap(),
        }
    }

    /// The ownership proof: `account` authorizes its own `execute`, signed by
    /// `key`, valid through `expiration`.
    fn proof(account: [u8; 32], key: ExternalKey, expiration: u32) -> SorobanAuthorizationEntry {
        let mut entry = SorobanAuthorizationEntry {
            credentials: SorobanCredentials::Address(SorobanAddressCredentials {
                address: contract_address(account),
                nonce: NONCE,
                signature_expiration_ledger: 0,
                signature: ScVal::Void,
            }),
            root_invocation: SorobanAuthorizedInvocation {
                function: SorobanAuthorizedFunction::ContractFn(execute(account)),
                sub_invocations: Default::default(),
            },
        };
        sign_auth_entry(&mut entry, &signer(key), network_id(PASSPHRASE), expiration).unwrap();
        entry
    }

    /// An unsigned envelope calling `call` with `auth`, from a throwaway source.
    fn envelope(call: InvokeContractArgs, auth: Vec<SorobanAuthorizationEntry>) -> TransactionEnvelope {
        TransactionEnvelope::Tx(TransactionV1Envelope {
            tx: Transaction {
                source_account: MuxedAccount::Ed25519(Uint256(Ed25519Key::throwaway("prover").public_key())),
                fee: 0,
                seq_num: SequenceNumber(0),
                cond: Preconditions::None,
                memo: Memo::None,
                operations: vec![Operation {
                    source_account: None,
                    body: OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
                        host_function: HostFunction::InvokeContract(call),
                        auth: auth.try_into().unwrap(),
                    }),
                }]
                .try_into()
                .unwrap(),
                ext: TransactionExt::V0,
            },
            signatures: Default::default(),
        })
    }

    fn check(transaction: TransactionEnvelope, ledger: CheckLedger) -> Result<CheckOutcome, String> {
        check_authorization(CheckRequest {
            network_passphrase: PASSPHRASE.into(),
            transaction_xdr: transaction.to_xdr(Limits::none()).unwrap(),
            ledger,
        })
        .map_err(|e| format!("{e:#}"))
    }

    fn refused(outcome: Result<CheckOutcome, String>) -> String {
        match outcome {
            Ok(CheckOutcome::Refused(reason)) => reason,
            other => panic!("expected refused, got {other:?}"),
        }
    }

    fn needs_state(outcome: Result<CheckOutcome, String>) -> Vec<Vec<u8>> {
        match outcome {
            Ok(CheckOutcome::NeedsState(keys)) => keys,
            other => panic!("expected needs-state, got {other:?}"),
        }
    }

    #[test]
    fn a_passkey_signed_self_execute_is_accepted() {
        let outcome = check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER + 10)]), ledger());
        assert!(matches!(outcome, Ok(CheckOutcome::Accepted)), "{outcome:?}");
    }

    /// `target.add(1, 2)`: a call that asks for nobody's authorization.
    fn add() -> InvokeContractArgs {
        InvokeContractArgs {
            contract_address: contract_address(TARGET),
            function_name: ScSymbol("add".try_into().unwrap()),
            args: vec![ScVal::I32(1), ScVal::I32(2)].try_into().unwrap(),
        }
    }

    fn assert_unused(reason: &str, account: [u8; 32]) {
        assert!(reason.starts_with("unused-authorization-entry"), "{reason}");
        assert!(reason.contains(&format!("{}.execute", contract_address(account))), "{reason}");
    }

    #[test]
    fn a_garbage_signed_entry_the_call_never_asks_for_is_refused() {
        // The call succeeds without asking ACCOUNT, so nothing would check
        // this signature.
        let reason = refused(check(envelope(add(), vec![garbage_signed()]), ledger()));
        assert_unused(&reason, ACCOUNT);
    }

    /// ACCOUNT's proof with a signature nothing could verify.
    fn garbage_signed() -> SorobanAuthorizationEntry {
        let mut entry = proof(ACCOUNT, passkey(), LEDGER + 10);
        let SorobanCredentials::Address(creds) = &mut entry.credentials else { unreachable!() };
        creds.signature = ScVal::Bytes(ScBytes(b"garbage".to_vec().try_into().unwrap()));
        entry
    }

    /// The enforcing run fails, so the check stops there with the call's own
    /// error and does not go on to report the entry as unused.
    #[test]
    fn a_call_failing_in_the_enforcing_run_is_refused_with_its_own_error() {
        let mut call = add();
        call.function_name = ScSymbol("no_such_function".try_into().unwrap());
        let reason = refused(check(envelope(call, vec![garbage_signed()]), ledger()));
        assert!(!reason.contains("unused-authorization-entry"), "{reason}");
        assert!(reason.contains("no_such_function"), "{reason}");
    }

    /// The enforcing run reads an unknown key, so the check stops there asking
    /// for it and does not go on to report the entry as unused.
    #[test]
    fn a_call_missing_state_in_the_enforcing_run_needs_state() {
        let mut ledger = ledger();
        let target = present(contract_instance_entry(TARGET, &wasm("add_i32"), None).unwrap());
        ledger.entries.retain(|e| e.entry_xdr != target.entry_xdr);
        let outcome = check(envelope(add(), vec![garbage_signed()]), ledger);
        assert_eq!(needs_state(outcome), vec![contract_instance_key(TARGET).to_xdr(Limits::none()).unwrap()]);
    }

    #[test]
    fn an_unused_entry_beside_a_valid_one_is_refused() {
        let auth = vec![proof(ACCOUNT, passkey(), LEDGER + 10), proof(OTHER_ACCOUNT, passkey(), LEDGER + 10)];
        let reason = refused(check(envelope(execute(ACCOUNT), auth), ledger()));
        assert_unused(&reason, OTHER_ACCOUNT);
    }

    #[test]
    fn a_tampered_signature_is_refused() {
        let mut entry = proof(ACCOUNT, passkey(), LEDGER + 10);
        // The signature covers the nonce; a different nonce is a different payload.
        let SorobanCredentials::Address(creds) = &mut entry.credentials else { unreachable!() };
        creds.nonce = NONCE + 1;
        let mut ledger = ledger();
        ledger.known_absent_keys.push(
            contract_data_key(ACCOUNT, ScVal::LedgerKeyNonce(ScNonceKey { nonce: NONCE + 1 }), ContractDataDurability::Temporary)
                .to_xdr(Limits::none())
                .unwrap(),
        );
        let reason = refused(check(envelope(execute(ACCOUNT), vec![entry]), ledger));
        assert_verifier_rejected(&reason);
    }

    /// The verifier traps on the signature and the account's `__check_auth`
    /// fails with it.
    fn assert_verifier_rejected(reason: &str) {
        assert!(reason.contains("VM call trapped") && reason.contains("verify"), "{reason}");
        assert!(reason.contains("failed account authentication"), "{reason}");
    }

    #[test]
    fn a_passkey_the_account_does_not_hold_is_refused() {
        let stranger = ExternalKey::WebAuthn { key: Secp256r1Key::throwaway("stranger"), credential_id: b"credential".to_vec() };
        let reason = refused(check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, stranger, LEDGER + 10)]), ledger()));
        // The account's own UnknownSigner (1), before any verifier runs.
        assert!(reason.contains("Contract(1)") && !reason.contains("verify"), "{reason}");
        assert!(reason.contains("failed account authentication"), "{reason}");
    }

    #[test]
    fn an_expired_entry_is_refused() {
        let reason = refused(check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER - 1)]), ledger()));
        assert!(reason.contains("signature has expired"), "{reason}");
    }

    #[test]
    fn an_entry_made_for_another_account_is_refused() {
        // Same passkey, valid signature, but it authorizes OTHER_ACCOUNT's
        // execute, so nothing authorizes ACCOUNT's.
        let reason = refused(check(envelope(execute(ACCOUNT), vec![proof(OTHER_ACCOUNT, passkey(), LEDGER + 10)]), ledger()));
        assert!(reason.contains("Unauthorized function call"), "{reason}");
        assert!(!reason.contains("failed account authentication"), "no account was asked: {reason}");
    }

    #[test]
    fn a_reused_nonce_is_refused() {
        let mut ledger = ledger();
        ledger.known_absent_keys.retain(|k| k != &nonce_key(ACCOUNT));
        let used = soroban_sim_core::contract_data_entry(
            ACCOUNT,
            ScVal::LedgerKeyNonce(ScNonceKey { nonce: NONCE }),
            ContractDataDurability::Temporary,
            ScVal::Void,
        );
        ledger.entries.push(present(used));
        let reason = refused(check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER + 10)]), ledger));
        assert!(reason.contains("nonce already exists"), "{reason}");
    }

    #[test]
    fn an_unproven_nonce_needs_state() {
        let mut ledger = ledger();
        ledger.known_absent_keys.retain(|k| k != &nonce_key(ACCOUNT));
        let outcome = check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER + 10)]), ledger);
        assert_eq!(needs_state(outcome), vec![nonce_key(ACCOUNT)]);
    }

    #[test]
    fn a_missing_account_needs_state() {
        let mut ledger = ledger();
        let instance = present(contract_instance_entry(ACCOUNT, &wasm("smart_account"), Some(account_storage(&passkey()))).unwrap());
        ledger.entries.retain(|e| e.entry_xdr != instance.entry_xdr);
        let outcome = check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER + 10)]), ledger);
        let keys = needs_state(outcome);
        assert!(keys.contains(&contract_instance_key(ACCOUNT).to_xdr(Limits::none()).unwrap()), "{keys:?}");
    }

    #[test]
    fn source_account_credentials_are_refused_unrun() {
        let mut entry = proof(ACCOUNT, passkey(), LEDGER + 10);
        entry.credentials = SorobanCredentials::SourceAccount;
        let reason = refused(check(envelope(execute(ACCOUNT), vec![entry]), ledger()));
        assert!(reason.contains("source-account credentials"), "{reason}");
    }

    #[test]
    fn another_protocol_cannot_be_checked() {
        let mut ledger = ledger();
        ledger.protocol_version -= 1;
        let err = check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER + 10)]), ledger).unwrap_err();
        assert!(err.contains("protocol"), "{err}");
    }

    #[test]
    fn a_fee_bump_cannot_be_checked() {
        let TransactionEnvelope::Tx(inner) = envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER + 10)]) else { unreachable!() };
        let bump = TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope {
            tx: FeeBumpTransaction {
                fee_source: inner.tx.source_account.clone(),
                fee: 0,
                inner_tx: FeeBumpTransactionInnerTx::Tx(inner),
                ext: FeeBumpTransactionExt::V0,
            },
            signatures: Default::default(),
        });
        let err = check(bump, ledger()).unwrap_err();
        assert!(err.contains("fee-bump"), "{err}");
    }

    #[test]
    fn undecodable_xdr_cannot_be_checked() {
        let err = check_authorization(CheckRequest { network_passphrase: PASSPHRASE.into(), transaction_xdr: vec![1, 2, 3], ledger: ledger() })
            .unwrap_err();
        assert!(format!("{err:#}").contains("TransactionEnvelope"), "{err:#}");
    }

    #[test]
    fn the_target_is_the_callers_to_supply() {
        // A target that exists on no network is read like any other contract:
        // without it the check asks for it rather than accepting or refusing.
        let mut ledger = ledger();
        let target = present(contract_instance_entry(TARGET, &wasm("add_i32"), None).unwrap());
        ledger.entries.retain(|e| e.entry_xdr != target.entry_xdr);
        let outcome = check(envelope(execute(ACCOUNT), vec![proof(ACCOUNT, passkey(), LEDGER + 10)]), ledger);
        assert_eq!(needs_state(outcome), vec![contract_instance_key(TARGET).to_xdr(Limits::none()).unwrap()]);
    }

    #[test]
    fn a_signature_for_another_network_is_refused() {
        let entry = proof(ACCOUNT, passkey(), LEDGER + 10);
        let outcome = check_authorization(CheckRequest {
            network_passphrase: "another network".into(),
            transaction_xdr: envelope(execute(ACCOUNT), vec![entry]).to_xdr(Limits::none()).unwrap(),
            ledger: ledger(),
        })
        .map_err(|e| format!("{e:#}"));
        assert_verifier_rejected(&refused(outcome));
    }
}

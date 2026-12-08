//! The typed enforcing check: run one contract call with the signed
//! authorization entries its transaction carries, in enforcing mode, and say
//! whether the host accepts it. Nothing is submitted and nothing is
//! substituted: a signature is checked by the host or by the account's own
//! `__check_auth`, exactly as on the network.
//!
//! The host checks an entry only when a `require_auth` in the call asks for
//! it, and ignores the rest. So the call is run a second time in recording
//! mode to learn which authorizations it requires, and a supplied entry that
//! is not matched to one of them is refused: accepted means every supplied
//! entry was consumed and verified. The match fails closed; see
//! [`check_authorization`] for the entries it refuses although the host would
//! verify them.

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use soroban_env_host::e2e_invoke::RecordingInvocationAuthMode;
use soroban_env_host::xdr::{
    AccountId, ContractEventBody, DiagnosticEvent, HostFunction, LedgerKey, Limits, OperationBody, ScAddress,
    ScError, ScVal, SorobanAuthorizationEntry, SorobanAuthorizedFunction, SorobanCredentials, TransactionEnvelope,
    TransactionV1Envelope, WriteXdr,
};
use soroban_env_host::{meta, HostError, LedgerInfo};
use soroban_simulation::simulation::{simulate_invoke_host_function_op, SimulationAdjustmentConfig};
use soroban_simulation::NetworkConfig;
use std::rc::Rc;

use crate::session::network_id;
use crate::{muxed_to_account_id, LedgerEntryWithLiveUntil, ThreeStateSnapshot, UnmappedPolicy};

/// The ledger the checked call runs against.
#[derive(Clone, Debug)]
pub struct CheckLedger {
    /// Must be this host's protocol.
    pub protocol_version: u32,
    /// The ledger the call runs in: signature expirations and TTLs are judged
    /// against it.
    pub sequence_number: u32,
    pub close_time: u64,
    /// Stroops, from the ledger header; native balances are checked against it.
    pub base_reserve: u32,
    /// Present entries, including the network's `ConfigSetting` entries.
    pub entries: Vec<LedgerEntryWithLiveUntil>,
    /// Keys proven absent. A key the call reads that is in neither list comes
    /// back as needs-state.
    pub absent_keys: Vec<LedgerKey>,
}

#[derive(Clone, Debug)]
pub struct CheckRequest {
    pub network_passphrase: String,
    /// One `InvokeHostFunction` operation and its signed authorization
    /// entries. The envelope's own signatures are not checked.
    pub transaction: TransactionEnvelope,
    pub ledger: CheckLedger,
}

/// What the host decided about the call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The call succeeded, every authorization it required was satisfied by
    /// the supplied entries, and every supplied entry was consumed by a
    /// `require_auth` and verified.
    Accepted,
    /// The host or a contract refused the call: the error and the diagnostics
    /// that explain it. Or the call succeeded and a supplied entry was not
    /// matched to any authorization it required: `unused-authorization-entry`,
    /// then the entry's address and root function.
    Refused(String),
    /// The call read these keys, which the ledger neither held nor listed as
    /// absent. Fetch them and check again.
    NeedsState(Vec<LedgerKey>),
}

/// Run the transaction's contract call in enforcing mode against `ledger`.
///
/// `Err` is reserved for a request that cannot be checked: an envelope that is
/// not exactly one `InvokeHostFunction` operation, a muxed source, a protocol
/// other than this host's, or XDR that does not encode. Whatever the host
/// decides about the call itself is a [`CheckOutcome`].
///
/// An entry with source-account credentials is refused without running the
/// call: it is authorized by the envelope's signatures, which this check does
/// not verify, so accepting it would accept an unsigned authorization.
///
/// A call that succeeds is run again in recording mode, and a supplied entry
/// whose address and whole root invocation are not matched to an authorization
/// that run records is refused as `unused-authorization-entry`: the check did
/// not verify it. If the recording run itself fails, its error is the refusal.
///
/// Known limits. Recording is not the enforcing run, so the match fails
/// closed: these entries are refused although the enforcing host would verify
/// them.
/// - An entry for a delegated or G-address signer that an account's
///   `__check_auth` asks for: recording does not run `__check_auth`.
/// - An entry whose signed tree differs from the tree the call requires, such
///   as an extra signed sub-invocation.
/// - Several entries for one address, which recording may merge into one
///   tree.
///
/// Tracking exactly which entries the enforcing run consumed is future work.
pub fn check_authorization(request: CheckRequest) -> Result<CheckOutcome> {
    let host_protocol = meta::INTERFACE_VERSION.protocol;
    if request.ledger.protocol_version != host_protocol {
        bail!(
            "this host runs protocol {host_protocol}, but the ledger is at protocol {}: use the build for that protocol",
            request.ledger.protocol_version
        );
    }
    let (host_function, auth, source) = single_invocation(&request.transaction)?;
    if auth.iter().any(|entry| matches!(entry.credentials, SorobanCredentials::SourceAccount)) {
        return Ok(CheckOutcome::Refused(
            "an authorization entry uses source-account credentials, which the envelope's signatures authorize; this check does not verify envelope signatures".into(),
        ));
    }

    let ledger = request.ledger;
    let snapshot =
        Rc::new(ThreeStateSnapshot::new(ledger.entries.clone(), ledger.absent_keys.clone(), UnmappedPolicy::Unknown)?);
    let probe = snapshot.clone();
    let network_config = match NetworkConfig::load_from_snapshot(snapshot.as_ref()) {
        Ok(config) => config,
        Err(err) => {
            let needed = probe.take_needed();
            if !needed.is_empty() {
                return Ok(CheckOutcome::NeedsState(needed));
            }
            return Err(err).context("loading network config from ledger entries");
        }
    };
    let mut ledger_info = LedgerInfo {
        protocol_version: ledger.protocol_version,
        sequence_number: ledger.sequence_number,
        timestamp: ledger.close_time,
        network_id: network_id(&request.network_passphrase),
        base_reserve: ledger.base_reserve,
        ..Default::default()
    };
    network_config.fill_config_fields_in_ledger_info(&mut ledger_info);
    let seed: [u8; 32] = Sha256::digest(request.transaction.to_xdr(Limits::none())?).into();

    let run = |snapshot: Rc<ThreeStateSnapshot>, auth_mode| {
        simulate_invoke_host_function_op(
            snapshot,
            &network_config,
            &SimulationAdjustmentConfig::no_adjustments(),
            &ledger_info,
            host_function.clone(),
            auth_mode,
            &source,
            seed,
            true,
        )
        .context("running the call")
    };

    let enforced = run(snapshot, RecordingInvocationAuthMode::Enforcing(auth.clone()))?;
    // A read of an unknown key is the authoritative needs-state signal; the
    // failure it caused is not the host's verdict.
    let needed = probe.take_needed();
    if !needed.is_empty() {
        return Ok(CheckOutcome::NeedsState(needed));
    }
    if let Err(e) = enforced.invoke_result {
        return Ok(CheckOutcome::Refused(refusal(&e, &enforced.diagnostic_events)));
    }

    // The host ignores an entry no `require_auth` asks for, so success alone
    // does not say every entry was verified. What the call requires is what it
    // records. Recording reads a nonce of its own making, which no ledger
    // lists; the enforcing run has shown every other key the call reads is
    // known, so here an unlisted key is absent.
    let recording = Rc::new(ThreeStateSnapshot::new(ledger.entries, ledger.absent_keys, UnmappedPolicy::Absent)?);
    let recorded = run(recording, RecordingInvocationAuthMode::recording(false, false))?;
    // Defensive: not reachable through the public API today, because
    // recording runs only after the enforcing run succeeded on the same
    // ledger.
    if let Err(e) = recorded.invoke_result {
        return Ok(CheckOutcome::Refused(refusal(&e, &recorded.diagnostic_events)));
    }
    let mut required = recorded.auth;
    for entry in &auth {
        let signer = credentials_address(&entry.credentials, &source);
        let consumed = required.iter().position(|r| {
            credentials_address(&r.credentials, &source) == signer && r.root_invocation == entry.root_invocation
        });
        match consumed {
            Some(index) => {
                required.swap_remove(index);
            }
            None => {
                return Ok(CheckOutcome::Refused(format!(
                    "unused-authorization-entry: the entry of {} authorizing {} was not matched to any authorization the call required, so the check did not verify it",
                    address(&signer),
                    root_function(&entry.root_invocation.function)
                )))
            }
        }
    }
    Ok(CheckOutcome::Accepted)
}

/// Whose authorization an entry is: source-account credentials are the
/// source's.
fn credentials_address(credentials: &SorobanCredentials, source: &AccountId) -> ScAddress {
    match credentials {
        SorobanCredentials::SourceAccount => ScAddress::Account(source.clone()),
        SorobanCredentials::Address(c) | SorobanCredentials::AddressV2(c) => c.address.clone(),
        SorobanCredentials::AddressWithDelegates(c) => c.address_credentials.address.clone(),
    }
}

fn root_function(function: &SorobanAuthorizedFunction) -> String {
    match function {
        SorobanAuthorizedFunction::ContractFn(call) => {
            format!("{}.{}", address(&call.contract_address), call.function_name.to_utf8_string_lossy())
        }
        SorobanAuthorizedFunction::CreateContractHostFn(_) | SorobanAuthorizedFunction::CreateContractV2HostFn(_) => {
            "create-contract".into()
        }
    }
}

/// The host's error, then every error the host or a contract reported on the
/// way, in order: `[contract] error: message`. A refusal inside an account's
/// `__check_auth` (a verifier trap, the account's own error code) shows here,
/// not only the `require_auth` failure it became.
fn refusal(error: &HostError, events: &[DiagnosticEvent]) -> String {
    let mut parts = vec![format!("{:?}", error.error)];
    for event in events {
        let ContractEventBody::V0(body) = &event.event.body;
        if body.topics.first() != Some(&ScVal::Symbol("error".try_into().expect("a valid symbol"))) {
            continue;
        }
        let mut words = vec![];
        let mut describe = |v: &ScVal| match v {
            ScVal::String(s) => words.push(s.to_utf8_string_lossy()),
            ScVal::Symbol(s) => words.push(s.to_utf8_string_lossy()),
            ScVal::Address(a) => words.push(address(a)),
            _ => {}
        };
        match &body.data {
            ScVal::Vec(Some(items)) => items.iter().for_each(&mut describe),
            other => describe(other),
        }
        // The host re-reports an error as it escalates; keep only a
        // contract's own error code from those reports.
        let contract_code = matches!(body.topics.get(1), Some(ScVal::Error(ScError::Contract(_))));
        if words.first().is_some_and(|w| w.starts_with("escalating")) {
            if !contract_code {
                continue;
            }
            words.clear();
        }
        let code = body.topics.get(1).map(|t| match t {
            ScVal::Error(e) => format!("{e:?}"),
            other => format!("{other:?}"),
        });
        let source = event.event.contract_id.as_ref().map(|id| format!("{}: ", stellar_strkey::Contract(id.0 .0)));
        let message = if words.is_empty() { String::new() } else { format!(": {}", words.join(" ")) };
        parts.push(format!("{}{}{message}", source.unwrap_or_default(), code.unwrap_or_default()));
    }
    parts.join("; ")
}

fn address(a: &ScAddress) -> String {
    match a {
        ScAddress::Contract(id) => stellar_strkey::Contract(id.0 .0).to_string(),
        other => other.to_string(),
    }
}

/// The envelope's one operation, which must invoke a host function, with its
/// authorization entries and its source (the operation's, else the
/// transaction's).
fn single_invocation(envelope: &TransactionEnvelope) -> Result<(HostFunction, Vec<SorobanAuthorizationEntry>, AccountId)> {
    let tx = match envelope {
        TransactionEnvelope::Tx(TransactionV1Envelope { tx, .. }) => tx,
        TransactionEnvelope::TxV0(_) => bail!("a v0 envelope cannot carry a contract call"),
        TransactionEnvelope::TxFeeBump(_) => bail!("a fee-bump envelope is not checked; check its inner transaction"),
    };
    let [operation] = tx.operations.as_slice() else {
        bail!("the transaction must have exactly one operation, not {}", tx.operations.len());
    };
    let OperationBody::InvokeHostFunction(invoke) = &operation.body else {
        bail!("the transaction's operation must be InvokeHostFunction");
    };
    let source = muxed_to_account_id(operation.source_account.as_ref().unwrap_or(&tx.source_account))
        .map_err(|e| anyhow!("{e:#}"))?;
    Ok((invoke.host_function.clone(), invoke.auth.to_vec(), source))
}

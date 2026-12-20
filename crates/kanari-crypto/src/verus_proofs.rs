use crate::encryption::verus_password_spec::{
    SPEC_MAX_PASSWORD_LEN, SPEC_MIN_PASSWORD_LEN, spec_password_length_valid,
};
use crate::keystore::store::verus_keystore_spec::{
    spec_key_count_within_limit, spec_version_non_empty,
};
use crate::security::verus_password_policy_spec::{
    SPEC_MAX_PASSWORD_LEN as SPEC_POLICY_MAX_PASSWORD_LEN, SPEC_MIN_RECOMMENDED_PASSWORD_LEN,
};
use crate::wallet::hd::verus_mnemonic_spec::spec_mnemonic_size_valid;
use crate::wallet::model::verus_wallet_lock_spec::{
    spec_signing_eligible, spec_wallet_lock_state_is_locked,
};
use vstd::prelude::*;

verus! {

// Verus cannot reference consts declared outside a verus! macro; this mirror
// is pinned to Keystore::MAX_KEYS_TO_VALIDATE by the compile-time assertion
// after the macro.
pub const SPEC_MAX_KEYS_TO_VALIDATE: usize = 10_000;

pub proof fn lemma_password_too_short_rejected(len: usize)
    requires len < SPEC_MIN_PASSWORD_LEN,
    ensures !spec_password_length_valid(len),
{
}

pub proof fn lemma_password_too_long_rejected(len: usize)
    requires len > SPEC_MAX_PASSWORD_LEN,
    ensures !spec_password_length_valid(len),
{
}

pub proof fn lemma_password_in_range_accepted(len: usize)
    requires SPEC_MIN_PASSWORD_LEN <= len <= SPEC_MAX_PASSWORD_LEN,
    ensures spec_password_length_valid(len),
{
}

pub proof fn lemma_password_empty_rejected()
    ensures !spec_password_length_valid(0usize),
{
}

/// Real production function contract checks (exec, calls production code).
pub fn proof_password_length_valid_accepts_min_len() {
    let ok = crate::encryption::password_length_valid(SPEC_MIN_PASSWORD_LEN);
    assert(ok);
}

pub fn proof_password_length_valid_rejects_short_len() {
    let ok = crate::encryption::password_length_valid(SPEC_MIN_PASSWORD_LEN - 1);
    assert(!ok);
}

pub fn proof_password_length_valid_accepts_max_len() {
    let ok = crate::encryption::password_length_valid(SPEC_MAX_PASSWORD_LEN);
    assert(ok);
}

pub fn proof_password_length_valid_rejects_too_long_len() {
    let ok = crate::encryption::password_length_valid(SPEC_MAX_PASSWORD_LEN + 1);
    assert(!ok);
}

pub fn proof_password_length_valid_rejects_zero() {
    let ok = crate::encryption::password_length_valid(0usize);
    assert(!ok);
}


pub proof fn lemma_recommended_password_too_short_rejected(len: usize)
    requires len < SPEC_MIN_RECOMMENDED_PASSWORD_LEN,
    ensures !crate::security::verus_password_policy_spec::spec_recommended_password_length_ok(len),
{
}

pub proof fn lemma_recommended_password_too_long_rejected(len: usize)
    requires len > SPEC_POLICY_MAX_PASSWORD_LEN,
    ensures !crate::security::verus_password_policy_spec::spec_recommended_password_length_ok(len),
{
}

pub proof fn lemma_recommended_password_in_range_accepted(len: usize)
    requires SPEC_MIN_RECOMMENDED_PASSWORD_LEN <= len <= SPEC_POLICY_MAX_PASSWORD_LEN,
    ensures crate::security::verus_password_policy_spec::spec_recommended_password_length_ok(len),
{
}

pub fn proof_recommended_password_length_accepts_16() {
    let ok = crate::security::recommended_password_length_ok(SPEC_MIN_RECOMMENDED_PASSWORD_LEN);
    assert(ok);
}

pub fn proof_recommended_password_length_rejects_15() {
    let ok = crate::security::recommended_password_length_ok(SPEC_MIN_RECOMMENDED_PASSWORD_LEN - 1);
    assert(!ok);
}

pub fn proof_recommended_password_length_rejects_too_long() {
    let ok = crate::security::recommended_password_length_ok(SPEC_POLICY_MAX_PASSWORD_LEN + 1);
    assert(!ok);
}


/// Relationship: recommended-strength length implies storage-length validity.
pub proof fn lemma_recommended_implies_storage_length_valid(len: usize)
    requires crate::security::verus_password_policy_spec::spec_recommended_password_length_ok(len),
    ensures spec_password_length_valid(len),
{
}

/// Relationship: storage-length validity does NOT imply recommended strength (counterexample boundary).
pub fn proof_storage_length_accepts_8_but_recommended_rejects_8() {
    let storage_ok = crate::encryption::password_length_valid(SPEC_MIN_PASSWORD_LEN);
    let recommended_ok = crate::security::recommended_password_length_ok(SPEC_MIN_PASSWORD_LEN);
    assert(storage_ok);
    assert(!recommended_ok);
}


pub proof fn lemma_keystore_key_count_limit_accepts_max(len: usize)
    requires len <= SPEC_MAX_KEYS_TO_VALIDATE,
    ensures spec_key_count_within_limit(len),
{
}

pub proof fn lemma_keystore_key_count_limit_rejects_overflow(len: usize)
    requires len > SPEC_MAX_KEYS_TO_VALIDATE,
    ensures !spec_key_count_within_limit(len),
{
}

pub fn proof_keystore_key_count_within_limit_accepts_boundary() {
    let ok = crate::keystore::store::key_count_within_limit(SPEC_MAX_KEYS_TO_VALIDATE);
    assert(ok);
}

pub fn proof_keystore_key_count_within_limit_rejects_over_limit() {
    let ok = crate::keystore::store::key_count_within_limit(SPEC_MAX_KEYS_TO_VALIDATE + 1);
    assert(!ok);
}


pub proof fn lemma_wallet_locked_when_no_private_key()
    ensures spec_wallet_lock_state_is_locked(0usize),
{
}

pub proof fn lemma_wallet_unlocked_when_private_key_present(len: usize)
    requires len > 0usize,
    ensures !spec_wallet_lock_state_is_locked(len),
{
}

pub fn proof_wallet_lock_state_helper() {
    let locked = crate::wallet::model::wallet_lock_state_is_locked(0usize);
    let unlocked = crate::wallet::model::wallet_lock_state_is_locked(32usize);
    assert(locked);
    assert(!unlocked);
}


pub proof fn lemma_mnemonic_size_rejects_empty(max: usize)
    ensures !spec_mnemonic_size_valid(0usize, max),
{
}

pub proof fn lemma_mnemonic_size_rejects_too_large(len: usize, max: usize)
    requires len > max,
    ensures !spec_mnemonic_size_valid(len, max),
{
}

pub proof fn lemma_mnemonic_size_accepts_in_range(len: usize, max: usize)
    requires len > 0usize && len <= max,
    ensures spec_mnemonic_size_valid(len, max),
{
}

pub fn proof_mnemonic_size_helper_boundaries() {
    let ok = crate::wallet::hd::mnemonic_size_valid(1usize, 10240usize);
    let bad_empty = crate::wallet::hd::mnemonic_size_valid(0usize, 10240usize);
    let bad_large = crate::wallet::hd::mnemonic_size_valid(10241usize, 10240usize);
    assert(ok);
    assert(!bad_empty);
    assert(!bad_large);
}


pub proof fn lemma_keystore_version_empty_rejected()
    ensures !spec_version_non_empty(0usize),
{
}

pub proof fn lemma_keystore_version_non_empty_accepted(len: usize)
    requires len > 0usize,
    ensures spec_version_non_empty(len),
{
}

pub fn proof_keystore_version_non_empty_helper() {
    let ok = crate::keystore::store::version_non_empty(1usize);
    let bad = crate::keystore::store::version_non_empty(0usize);
    assert(ok);
    assert(!bad);
}


pub proof fn lemma_locked_wallet_not_signing_eligible(password_bound: bool)
    ensures !spec_signing_eligible(true, password_bound),
{
}

pub proof fn lemma_unbound_password_not_signing_eligible(is_locked: bool)
    ensures !spec_signing_eligible(is_locked, false),
{
}

pub proof fn lemma_unlocked_and_bound_is_signing_eligible()
    ensures spec_signing_eligible(false, true),
{
}

pub fn proof_signing_eligible_helper() {
    let ok = crate::wallet::model::signing_eligible(false, true);
    let bad1 = crate::wallet::model::signing_eligible(true, true);
    let bad2 = crate::wallet::model::signing_eligible(false, false);
    assert(ok);
    assert(!bad1);
    assert(!bad2);
}


pub proof fn lemma_keystore_validate_basic_preconditions(version_len: usize, key_count: usize)
    requires spec_version_non_empty(version_len), spec_key_count_within_limit(key_count),
    ensures spec_version_non_empty(version_len) && spec_key_count_within_limit(key_count),
{
}

pub proof fn lemma_lock_transition_makes_locked()
    ensures spec_wallet_lock_state_is_locked(0usize),
{
}

pub proof fn lemma_signing_requires_unlocked_state(private_key_len: usize, password_bound: bool)
    requires spec_signing_eligible(spec_wallet_lock_state_is_locked(private_key_len), password_bound),
    ensures private_key_len > 0usize && password_bound,
{
}


pub open spec fn spec_windows_acl_policy_allows(
    user_identity_valid: bool,
    saw_ace: bool,
    owner_full_present: bool,
    inherited_present: bool,
    deny_present: bool,
    unexpected_principal_present: bool,
    bad_logon_session_present: bool,
) -> bool {
    user_identity_valid
        && saw_ace
        && owner_full_present
        && !inherited_present
        && !deny_present
        && !unexpected_principal_present
        && !bad_logon_session_present
}

pub fn windows_acl_policy_allows(
    user_identity_valid: bool,
    saw_ace: bool,
    owner_full_present: bool,
    inherited_present: bool,
    deny_present: bool,
    unexpected_principal_present: bool,
    bad_logon_session_present: bool,
) -> (r: bool)
    ensures
        r == spec_windows_acl_policy_allows(
            user_identity_valid,
            saw_ace,
            owner_full_present,
            inherited_present,
            deny_present,
            unexpected_principal_present,
            bad_logon_session_present,
        ),
{
    user_identity_valid
        && saw_ace
        && owner_full_present
        && !inherited_present
        && !deny_present
        && !unexpected_principal_present
        && !bad_logon_session_present
}

pub proof fn lemma_acl_policy_rejects_invalid_user()
    ensures
        !spec_windows_acl_policy_allows(false, true, true, false, false, false, false),
{
}

pub proof fn lemma_acl_policy_rejects_inherited()
    ensures
        !spec_windows_acl_policy_allows(true, true, true, true, false, false, false),
{
}

pub proof fn lemma_acl_policy_rejects_deny()
    ensures
        !spec_windows_acl_policy_allows(true, true, true, false, true, false, false),
{
}

pub proof fn lemma_acl_policy_rejects_unexpected_principal()
    ensures
        !spec_windows_acl_policy_allows(true, true, true, false, false, true, false),
{
}

pub proof fn lemma_acl_policy_rejects_bad_logon_session()
    ensures
        !spec_windows_acl_policy_allows(true, true, true, false, false, false, true),
{
}

pub proof fn lemma_acl_policy_accepts_minimal_owner_only()
    ensures
        spec_windows_acl_policy_allows(true, true, true, false, false, false, false),
{
}

pub proof fn lemma_acl_policy_requires_owner_full()
    ensures
        !spec_windows_acl_policy_allows(true, true, false, false, false, false, false),
{
}

pub fn proof_windows_acl_policy_helper() {
    let ok = windows_acl_policy_allows(true, true, true, false, false, false, false);
    let bad = windows_acl_policy_allows(true, true, true, true, false, false, false);
    assert(ok);
    assert(!bad);
}


/// Model-only assumptions for Win32 handle inspection semantics.
/// This is NOT a proof of Windows kernel/API behavior; it proves our decision logic
/// given boolean observations that a correct syscall wrapper would provide.
pub open spec fn spec_win32_handle_path_is_safe_for_keystore_file(
    is_reparse_point: bool,
    is_directory: bool,
    is_regular_file: bool,
) -> bool {
    !is_reparse_point && !is_directory && is_regular_file
}

pub fn win32_handle_path_is_safe_for_keystore_file(
    is_reparse_point: bool,
    is_directory: bool,
    is_regular_file: bool,
) -> (r: bool)
    ensures
        r == spec_win32_handle_path_is_safe_for_keystore_file(
            is_reparse_point,
            is_directory,
            is_regular_file,
        ),
{
    !is_reparse_point && !is_directory && is_regular_file
}

pub proof fn lemma_win32_model_rejects_reparse_point()
    ensures !spec_win32_handle_path_is_safe_for_keystore_file(true, false, true),
{
}

pub proof fn lemma_win32_model_rejects_directory()
    ensures !spec_win32_handle_path_is_safe_for_keystore_file(false, true, false),
{
}

pub proof fn lemma_win32_model_rejects_non_regular_file()
    ensures !spec_win32_handle_path_is_safe_for_keystore_file(false, false, false),
{
}

pub proof fn lemma_win32_model_accepts_regular_non_reparse_file()
    ensures spec_win32_handle_path_is_safe_for_keystore_file(false, false, true),
{
}


/// TOCTOU model (assumption-level): metadata check and opened-handle check are separate observations.
/// A safe wrapper must reject when the opened-handle observation is unsafe, even if a prior metadata
/// observation looked safe. This models the decision rule, not OS scheduling/race behavior.
pub open spec fn spec_safe_open_decision(
    metadata_claimed_safe: bool,
    handle_observed_safe: bool,
) -> bool {
    metadata_claimed_safe && handle_observed_safe
}

pub fn safe_open_decision(metadata_claimed_safe: bool, handle_observed_safe: bool) -> (r: bool)
    ensures r == spec_safe_open_decision(metadata_claimed_safe, handle_observed_safe),
{
    metadata_claimed_safe && handle_observed_safe
}

pub proof fn lemma_toctou_model_rejects_when_handle_observation_unsafe()
    ensures !spec_safe_open_decision(true, false),
{
}

pub proof fn lemma_toctou_model_rejects_when_metadata_unsafe()
    ensures !spec_safe_open_decision(false, true),
{
}

pub proof fn lemma_toctou_model_accepts_only_when_both_safe()
    ensures spec_safe_open_decision(true, true),
{
}


/// Wallet signing state-machine model (assumption-level over observed booleans).
/// Proves fail-closed decision rules, not the full runtime/crypto implementation.
pub open spec fn spec_wallet_can_sign_model(
    private_key_present: bool,
    password_bound: bool,
    password_verified: bool,
) -> bool {
    private_key_present && password_bound && password_verified
}

pub fn wallet_can_sign_model(
    private_key_present: bool,
    password_bound: bool,
    password_verified: bool,
) -> (r: bool)
    ensures r == spec_wallet_can_sign_model(private_key_present, password_bound, password_verified),
{
    private_key_present && password_bound && password_verified
}

pub proof fn lemma_wallet_model_rejects_when_locked_no_private_key()
    ensures !spec_wallet_can_sign_model(false, true, true),
{}

pub proof fn lemma_wallet_model_rejects_when_password_unbound()
    ensures !spec_wallet_can_sign_model(true, false, true),
{}

pub proof fn lemma_wallet_model_rejects_when_password_not_verified()
    ensures !spec_wallet_can_sign_model(true, true, false),
{}

pub proof fn lemma_wallet_model_accepts_only_full_preconditions()
    ensures spec_wallet_can_sign_model(true, true, true),
{}


/// Crypto/IO boundary model (ASSUMPTIONS, not proofs of external libs/OS).
/// We model external outcomes as booleans and prove our fail-closed decisions.
pub open spec fn spec_crypto_decrypt_accept(
    kdf_ok: bool,
    nonce_ok: bool,
    auth_tag_ok: bool,
    aad_ok: bool,
) -> bool {
    kdf_ok && nonce_ok && auth_tag_ok && aad_ok
}

pub fn crypto_decrypt_accept(kdf_ok: bool, nonce_ok: bool, auth_tag_ok: bool, aad_ok: bool) -> (r: bool)
    ensures r == spec_crypto_decrypt_accept(kdf_ok, nonce_ok, auth_tag_ok, aad_ok),
{
    kdf_ok && nonce_ok && auth_tag_ok && aad_ok
}

pub proof fn lemma_crypto_rejects_bad_kdf()
    ensures !spec_crypto_decrypt_accept(false, true, true, true),
{}
pub proof fn lemma_crypto_rejects_bad_nonce()
    ensures !spec_crypto_decrypt_accept(true, false, true, true),
{}
pub proof fn lemma_crypto_rejects_bad_auth_tag()
    ensures !spec_crypto_decrypt_accept(true, true, false, true),
{}
pub proof fn lemma_crypto_rejects_bad_aad()
    ensures !spec_crypto_decrypt_accept(true, true, true, false),
{}
pub proof fn lemma_crypto_accepts_only_all_valid()
    ensures spec_crypto_decrypt_accept(true, true, true, true),
{}


/// Handle-identity TOCTOU model: the DACL handle and the current-path probe
/// must refer to the same object, and the probe must not be a reparse point.
/// Models our decision rule; OS identity semantics are an assumption boundary.
pub open spec fn spec_handle_identity_matches(
    h_volume: u64,
    h_index_high: u32,
    h_index_low: u32,
    p_volume: u64,
    p_index_high: u32,
    p_index_low: u32,
) -> bool {
    h_volume == p_volume && h_index_high == p_index_high && h_index_low == p_index_low
}

pub fn handle_identity_matches(
    h_volume: u64,
    h_index_high: u32,
    h_index_low: u32,
    p_volume: u64,
    p_index_high: u32,
    p_index_low: u32,
) -> (r: bool)
    ensures
        r == spec_handle_identity_matches(
            h_volume, h_index_high, h_index_low, p_volume, p_index_high, p_index_low,
        ),
{
    h_volume == p_volume && h_index_high == p_index_high && h_index_low == p_index_low
}

pub open spec fn spec_safe_dacl_handle(probe_not_reparse: bool, identity_matches: bool) -> bool {
    probe_not_reparse && identity_matches
}

pub fn safe_dacl_handle(probe_not_reparse: bool, identity_matches: bool) -> (r: bool)
    ensures r == spec_safe_dacl_handle(probe_not_reparse, identity_matches),
{
    probe_not_reparse && identity_matches
}

pub proof fn lemma_dacl_handle_rejects_reparse_probe()
    ensures !spec_safe_dacl_handle(false, true),
{}

pub proof fn lemma_dacl_handle_rejects_identity_mismatch()
    ensures !spec_safe_dacl_handle(true, false),
{}

pub proof fn lemma_dacl_handle_accepts_validated_object()
    ensures spec_safe_dacl_handle(true, true),
{}

pub proof fn lemma_identity_mismatch_detected(h_volume: u64, p_volume: u64)
    requires h_volume != p_volume,
    ensures
        !spec_handle_identity_matches(h_volume, 0u32, 0u32, p_volume, 0u32, 0u32),
{}

} // verus!

const _: () = {
    assert!(SPEC_MAX_KEYS_TO_VALIDATE == crate::keystore::store::Keystore::MAX_KEYS_TO_VALIDATE);
};

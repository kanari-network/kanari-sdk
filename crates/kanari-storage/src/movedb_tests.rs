use super::{
    MAX_STATE_CF_SHARDS, bytes_from_mb_u64, clamp_i32, env_i32_clamped, shard_index_for_key,
    state_cf_name,
};

#[test]
fn clamp_i32_keeps_rocksdb_tuning_in_safe_range() {
    assert_eq!(clamp_i32(-10, 1, 64), 1);
    assert_eq!(clamp_i32(8, 1, 64), 8);
    assert_eq!(clamp_i32(10_000, 1, 64), 64);
    assert_eq!(clamp_i32(10, 64, 1), 10);
    assert_eq!(clamp_i32(100, 64, 1), 64);
}

#[test]
fn env_i32_clamped_clamps_missing_or_invalid_defaults() {
    let missing_name = "KANARI_TEST_DB_CLAMP_MISSING_DEFAULT";
    let invalid_name = "KANARI_TEST_DB_CLAMP_INVALID_DEFAULT";
    unsafe {
        std::env::remove_var(missing_name);
        std::env::set_var(invalid_name, "not-an-int");
    }

    assert_eq!(env_i32_clamped(missing_name, 64, 1, 8), 8);
    assert_eq!(env_i32_clamped(invalid_name, 0, 1, 8), 1);

    unsafe {
        std::env::remove_var(invalid_name);
    }
}

#[test]
fn bytes_from_mb_u64_saturates_on_overflow() {
    assert_eq!(bytes_from_mb_u64(256), 256 * 1024 * 1024);
    assert_eq!(bytes_from_mb_u64(u64::MAX), u64::MAX);
}

#[test]
fn shard_index_for_key_is_stable_and_bounded() {
    let key = b"object:0xabc";
    let first = shard_index_for_key(key, 8);
    assert_eq!(first, shard_index_for_key(key, 8));
    assert!(first < 8);
    assert!(shard_index_for_key(b"", 1) < 1);
    assert!(shard_index_for_key(key, MAX_STATE_CF_SHARDS) < MAX_STATE_CF_SHARDS);
    assert_eq!(state_cf_name(first), format!("state_{first}"));
}

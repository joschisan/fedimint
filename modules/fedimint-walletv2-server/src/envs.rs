/// Set to 1/true to stop this guardian from scanning its mempool for pending
/// receives.
///
/// Enumerating a mempool costs one transaction fetch per mempool entry the
/// guardian has not already cached, which on a busy mainnet node is a large
/// burst of RPC work every time the cache is cold. A guardian that would rather
/// not pay for it can turn the mempool half of the pending view off and report
/// confirmations only, exactly as an esplora-backed guardian already does.
pub const FM_WALLETV2_DISABLE_MEMPOOL_SCAN_ENV: &str = "FM_WALLETV2_DISABLE_MEMPOOL_SCAN";

/// Set to 1/true while generating the config of a new federation to have its
/// wallet hold funds in a taproot output and sign with FROST (BIP 445) instead
/// of a P2WSH multisig. Existing federations keep their descriptor.
pub const FM_WALLETV2_FROST_ENV: &str = "FM_WALLETV2_FROST";

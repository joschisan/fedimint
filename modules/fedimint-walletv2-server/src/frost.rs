//! Signing for `Frost` federations: a FROST threshold signature (BIP 445) on a
//! taproot key spend, coordinated through consensus in the style of ROAST.
//!
//! Every guardian appends one public nonce pair per input to an append-only
//! nonce log per unsigned transaction. Consecutive chunks of threshold entries
//! are the signing sessions, so session membership is a pure function of
//! consensus state. A guardian's signature shares for the session of its
//! latest entry travel in the same consensus item as its next entry, and it
//! only ever has one entry without shares. A crashed guardian therefore never
//! appends a replacement and drops out of every later session, so some session
//! completes within `n - t + 1` attempts, without a timer deciding that a
//! session failed.

use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use bip445::{
    AggregatePublicKey, PublicKeyShare, PublicNonce, SecretKeyShare, SecretNonce, SignatureShare,
    aggregate_signature_shares, derive_nonce, derive_public_nonce, sign_share,
    verify_signature_share,
};
use bitcoin::hashes::{Hash, sha256};
use bitcoin::sighash::{Prevouts, SighashCache, TapSighashType};
use bitcoin::{TxOut, Txid, Witness};
use fedimint_core::db::{DatabaseTransaction, IDatabaseTransactionOpsCoreTyped};
use fedimint_core::encoding::Encodable;
use fedimint_core::util::FmtCompact as _;
use fedimint_core::{NumPeersExt, PeerId};
use fedimint_logging::LOG_MODULE_WALLETV2;
use fedimint_walletv2_common::config::WalletDescriptor;
use fedimint_walletv2_common::{WalletConsensusItem, frost_tweaks};
use futures::StreamExt;
use tracing::{debug, info};

use crate::db::{
    NonceEntry, NonceLogKey, NonceLogTxidPrefix, SignatureSharesKey, SignatureSharesTxidPrefix,
    UnconfirmedTxKey, UnsignedTxKey,
};
use crate::{FederationTx, Wallet};

impl Wallet {
    fn agg_pk(&self) -> AggregatePublicKey {
        match self.cfg.consensus.descriptor {
            WalletDescriptor::Frost(agg_pk) => agg_pk,
            WalletDescriptor::Wsh => panic!("The federation does not use FROST"),
        }
    }

    fn threshold(&self) -> usize {
        self.cfg.consensus.bitcoin_pks.to_num_peers().threshold()
    }

    /// The nonce log of the transaction in order.
    async fn nonce_log(&self, dbtx: &mut DatabaseTransaction<'_>, txid: Txid) -> Vec<NonceEntry> {
        dbtx.find_by_prefix(&NonceLogTxidPrefix(txid))
            .await
            .map(|(key, entry)| (key.1, entry))
            .collect::<BTreeMap<u64, NonceEntry>>()
            .await
            .into_values()
            .collect()
    }

    /// Determines the next item to propose for an unsigned transaction: our
    /// signature shares plus our next nonce entry if we are a member of a
    /// complete signing session we have not signed yet, or our initial nonce
    /// entry if we have never entered the log. Items are re-proposed until
    /// they are accepted; the handlers reject duplicates.
    pub(crate) async fn signing_session_proposal(
        &self,
        dbtx: &mut DatabaseTransaction<'_>,
        txid: Txid,
        unsigned_tx: &FederationTx,
    ) -> Option<WalletConsensusItem> {
        let log = self.nonce_log(dbtx, txid).await;

        let inputs = unsigned_tx.spent_tx_outs.len();

        let Some(latest) = log.iter().rposition(|entry| entry.0 == self.our_peer_id) else {
            let public_nonces = self
                .derive_secret_nonces(txid, 0, inputs)
                .iter()
                .map(derive_public_nonce)
                .collect();

            return Some(WalletConsensusItem::Nonces(txid, public_nonces));
        };

        // Our latest entry's session is always unsigned by us, since our shares
        // are stored in the same atomic step that appends our next entry. If its
        // chunk is still incomplete we idle; once it completes we re-propose our
        // deterministic shares until they are accepted.
        let session = latest / self.threshold();

        let chunk = log
            .iter()
            .skip(session * self.threshold())
            .take(self.threshold())
            .cloned()
            .collect::<Vec<NonceEntry>>();

        if chunk.len() < self.threshold() {
            return None;
        }

        let generation = log
            .iter()
            .filter(|entry| entry.0 == self.our_peer_id)
            .count() as u64
            - 1;

        let shares = self.sign_tx_frost(
            unsigned_tx,
            self.derive_secret_nonces(txid, generation, inputs),
            &chunk,
        );

        let public_nonces = self
            .derive_secret_nonces(txid, generation + 1, inputs)
            .iter()
            .map(derive_public_nonce)
            .collect();

        Some(WalletConsensusItem::SignatureShares(
            txid,
            shares,
            public_nonces,
        ))
    }

    /// Derives the secret nonces for our nonce entry of the given generation,
    /// where generation n is our n-th entry in the transaction's log.
    /// Deterministic derivation is safe here because the log's total order
    /// fixes each entry's signing session before any share is computed, the
    /// message is fixed by the txid and a txid is never signed as a fresh
    /// transaction twice - so every nonce meets exactly one signing context,
    /// even across crash recovery.
    fn derive_secret_nonces(&self, txid: Txid, generation: u64, inputs: usize) -> Vec<SecretNonce> {
        (0..inputs as u64)
            .map(|input| {
                let seed = (txid, generation, input).consensus_hash::<sha256::Hash>();

                derive_nonce(
                    &SecretKeyShare(self.cfg.private.bitcoin_sk),
                    &seed.to_byte_array(),
                )
            })
            .collect()
    }

    pub(crate) async fn process_nonces(
        &self,
        dbtx: &mut DatabaseTransaction<'_>,
        txid: Txid,
        nonces: Vec<PublicNonce>,
        peer: PeerId,
    ) -> anyhow::Result<()> {
        let unsigned = dbtx
            .get_value(&UnsignedTxKey(txid))
            .await
            .context("Unsigned transaction does not exist")?;

        ensure!(
            nonces.len() == unsigned.spent_tx_outs.len(),
            "Incorrect number of nonces"
        );

        let log = self.nonce_log(dbtx, txid).await;

        ensure!(
            log.iter().all(|entry| entry.0 != peer),
            "Nonce entry is redundant"
        );

        dbtx.insert_new_entry(
            &NonceLogKey(txid, log.len() as u64),
            &NonceEntry(peer, nonces),
        )
        .await;

        Ok(())
    }

    pub(crate) async fn process_signature_shares(
        &self,
        dbtx: &mut DatabaseTransaction<'_>,
        txid: Txid,
        shares: Vec<SignatureShare>,
        nonces: Vec<PublicNonce>,
        peer: PeerId,
    ) -> anyhow::Result<()> {
        let mut unsigned = dbtx
            .get_value(&UnsignedTxKey(txid))
            .await
            .context("Unsigned transaction does not exist")?;

        ensure!(
            shares.len() == unsigned.spent_tx_outs.len(),
            "Incorrect number of signature shares"
        );

        ensure!(
            nonces.len() == unsigned.spent_tx_outs.len(),
            "Incorrect number of nonces"
        );

        let log = self.nonce_log(dbtx, txid).await;

        // The session of the guardian's latest entry is the only one it might
        // not have signed yet, since appending an entry requires signing the
        // session of the previous one.
        let latest = log
            .iter()
            .rposition(|entry| entry.0 == peer)
            .context("Guardian has no nonce entry")?;

        let session = latest / self.threshold();

        let chunk_range = session * self.threshold()..(session + 1) * self.threshold();

        let chunk = log
            .get(chunk_range.clone())
            .context("The signing session of the guardian's latest entry is still forming")?;

        let pk = PublicKeyShare(
            *self
                .cfg
                .consensus
                .bitcoin_pks
                .get(&peer)
                .expect("Failed to get public key of peer from config"),
        );

        let sighashes = self.taproot_sighashes(&unsigned);

        for (index, ((utxo, msg), share)) in unsigned
            .spent_tx_outs
            .iter()
            .zip(&sighashes)
            .zip(&shares)
            .enumerate()
        {
            ensure!(
                verify_signature_share(
                    *msg,
                    peer.to_usize() as u64,
                    &pk,
                    share,
                    &nonce_column(chunk, index),
                    &self.agg_pk(),
                    &frost_tweaks(&utxo.tweak),
                ),
                "Invalid signature share"
            );
        }

        dbtx.insert_new_entry(&SignatureSharesKey(txid, latest as u64), &shares)
            .await;

        dbtx.insert_new_entry(
            &NonceLogKey(txid, log.len() as u64),
            &NonceEntry(peer, nonces),
        )
        .await;

        let mut responses = Vec::new();

        for index in chunk_range {
            match dbtx
                .get_value(&SignatureSharesKey(txid, index as u64))
                .await
            {
                Some(shares) => responses.push(shares),
                None => return Ok(()),
            }
        }

        self.finalize_tx_frost(&mut unsigned, &sighashes, chunk, &responses);

        dbtx.remove_entry(&UnsignedTxKey(txid)).await;

        dbtx.remove_by_prefix(&NonceLogTxidPrefix(txid)).await;

        dbtx.remove_by_prefix(&SignatureSharesTxidPrefix(txid))
            .await;

        dbtx.insert_new_entry(&UnconfirmedTxKey(txid), &unsigned)
            .await;

        if let Err(err) = self.btc_rpc.submit_transaction(unsigned.tx).await {
            debug!(
                target: LOG_MODULE_WALLETV2,
                err = %err.fmt_compact(),
                "Error broadcasting finalized transaction"
            );
        }

        Ok(())
    }

    /// The BIP341 key spend sighash of every input of the transaction.
    fn taproot_sighashes(&self, unsigned_tx: &FederationTx) -> Vec<[u8; 32]> {
        let prevouts = unsigned_tx
            .spent_tx_outs
            .iter()
            .map(|utxo| TxOut {
                value: utxo.value,
                script_pubkey: self.script_pubkey(&utxo.tweak),
            })
            .collect::<Vec<TxOut>>();

        let mut sighash_cache = SighashCache::new(unsigned_tx.tx.clone());

        (0..unsigned_tx.spent_tx_outs.len())
            .map(|index| {
                sighash_cache
                    .taproot_key_spend_signature_hash(
                        index,
                        &Prevouts::All(&prevouts),
                        TapSighashType::Default,
                    )
                    .expect("Failed to compute taproot key spend sighash")
                    .to_byte_array()
            })
            .collect()
    }

    fn sign_tx_frost(
        &self,
        unsigned_tx: &FederationTx,
        secret_nonces: Vec<SecretNonce>,
        chunk: &[NonceEntry],
    ) -> Vec<SignatureShare> {
        unsigned_tx
            .spent_tx_outs
            .iter()
            .zip(self.taproot_sighashes(unsigned_tx))
            .zip(secret_nonces)
            .enumerate()
            .map(|(index, ((utxo, msg), nonce))| {
                sign_share(
                    msg,
                    &SecretKeyShare(self.cfg.private.bitcoin_sk),
                    nonce,
                    &nonce_column(chunk, index),
                    self.our_peer_id.to_usize() as u64,
                    &self.agg_pk(),
                    &frost_tweaks(&utxo.tweak),
                )
            })
            .collect()
    }

    fn finalize_tx_frost(
        &self,
        federation_tx: &mut FederationTx,
        sighashes: &[[u8; 32]],
        chunk: &[NonceEntry],
        responses: &[Vec<SignatureShare>],
    ) {
        assert_eq!(
            federation_tx.spent_tx_outs.len(),
            federation_tx.tx.input.len()
        );

        for (index, (utxo, msg)) in federation_tx
            .spent_tx_outs
            .iter()
            .zip(sighashes)
            .enumerate()
        {
            let shares = chunk
                .iter()
                .zip(responses)
                .map(|(entry, shares)| (entry.0.to_usize() as u64, shares[index]))
                .collect::<BTreeMap<u64, SignatureShare>>();

            let signature = aggregate_signature_shares(
                *msg,
                &nonce_column(chunk, index),
                &shares,
                &self.agg_pk(),
                &frost_tweaks(&utxo.tweak),
            );

            assert!(
                bip445::verify(*msg, &signature, &self.agg_pk(), &frost_tweaks(&utxo.tweak)),
                "Aggregated signature failed verification"
            );

            federation_tx.tx.input[index].witness =
                Witness::p2tr_key_spend(&bitcoin::taproot::Signature {
                    signature,
                    sighash_type: TapSighashType::Default,
                });
        }

        info!(
            target: LOG_MODULE_WALLETV2,
            inputs = federation_tx.tx.input.len(),
            vbytes = federation_tx.tx.vsize(),
            "Finalized FROST transaction"
        );
    }
}

/// The nonces of a signing session for a single transaction input, keyed by
/// the signer indices BIP 445 interpolates over.
fn nonce_column(chunk: &[NonceEntry], index: usize) -> BTreeMap<u64, PublicNonce> {
    chunk
        .iter()
        .map(|entry| (entry.0.to_usize() as u64, entry.1[index]))
        .collect()
}

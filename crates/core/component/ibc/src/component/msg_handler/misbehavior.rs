use anyhow::{Context, Result};
use async_trait::async_trait;
use cnidarium::{StateRead, StateWrite};
use ibc_types::core::client::events;
use ibc_types::core::client::{msgs::MsgSubmitMisbehaviour, ClientId};
use ibc_types::lightclients::tendermint::client_state::ClientState as TendermintClientState;
use ibc_types::lightclients::tendermint::header::Header as TendermintHeader;
use ibc_types::lightclients::tendermint::misbehaviour::Misbehaviour as TendermintMisbehavior;
use tendermint_light_client_verifier::{
    types::{TrustedBlockState, UntrustedBlockState},
    ProdVerifier, Verdict, Verifier,
};

use super::update_client::verify_header_validator_set;
use super::MsgHandler;
use crate::component::client::StateWriteExt as _;
use crate::component::light_client::{ClientKindRead as _, LightClientKind};
use crate::component::{bnb, eth, polkadot, HostInterface};
use crate::component::{ics02_validation, ClientStateReadExt as _};

#[async_trait]
impl MsgHandler for MsgSubmitMisbehaviour {
    async fn check_stateless<H>(&self) -> Result<()> {
        // Non-Tendermint misbehaviour is verified statefully in its client module.
        if bnb::is_bnb_misbehaviour(&self.misbehaviour)
            || eth::is_eth_misbehaviour(&self.misbehaviour)
            || polkadot::is_polkadot_misbehaviour(&self.misbehaviour)
        {
            return Ok(());
        }
        misbehavior_is_tendermint(self)?;
        let untrusted_misbehavior =
            ics02_validation::get_tendermint_misbehavior(self.misbehaviour.clone())?;
        // misbehavior must either contain equivocation or timestamp monotonicity violation
        if !misbehavior_equivocation_violation(&untrusted_misbehavior)
            && !misbehavior_timestamp_monotonicity_violation(&untrusted_misbehavior)
        {
            anyhow::bail!(
                "misbehavior must either contain equivocation or timestamp monotonicity violation"
            );
        }

        Ok(())
    }

    async fn try_execute<S: StateWrite, H, HI: HostInterface>(&self, mut state: S) -> Result<()> {
        tracing::debug!(msg = ?self);
        if bnb::is_bnb_misbehaviour(&self.misbehaviour) {
            return bnb::execute_misbehaviour::<S, HI>(state, self).await;
        }
        if eth::is_eth_misbehaviour(&self.misbehaviour) {
            return eth::execute_misbehaviour::<S, HI>(state, self).await;
        }
        if polkadot::is_polkadot_misbehaviour(&self.misbehaviour) {
            return polkadot::execute_misbehaviour::<S, HI>(state, self).await;
        }

        let kind = state.client_kind(&self.client_id).await?;
        match kind {
            LightClientKind::Bnb => return bnb::execute_misbehaviour::<S, HI>(state, self).await,
            LightClientKind::Eth => return eth::execute_misbehaviour::<S, HI>(state, self).await,
            LightClientKind::Polkadot => {
                return polkadot::execute_misbehaviour::<S, HI>(state, self).await;
            }
            LightClientKind::Tendermint => {
                let untrusted_misbehavior =
                    ics02_validation::get_tendermint_misbehavior(self.misbehaviour.clone())?;
                let frozen_client = verify_tendermint_misbehaviour::<&S, HI>(
                    &state,
                    &self.client_id,
                    &untrusted_misbehavior,
                )
                .await?;
                state.put_client(&self.client_id, frozen_client);
            }
        }

        state.record(
            events::ClientMisbehaviour {
                client_id: self.client_id.clone(),
                client_type: kind.client_type(),
            }
            .into(),
        );

        Ok(())
    }
}

/// Verify Tendermint misbehaviour evidence against the stored client and
/// return the frozen client state to store. Does not write.
pub(crate) async fn verify_tendermint_misbehaviour<S: StateRead, HI: HostInterface>(
    state: S,
    client_id: &ClientId,
    untrusted_misbehavior: &TendermintMisbehavior,
) -> Result<TendermintClientState> {
    // misbehavior must either contain equivocation or timestamp monotonicity violation
    if !misbehavior_equivocation_violation(untrusted_misbehavior)
        && !misbehavior_timestamp_monotonicity_violation(untrusted_misbehavior)
    {
        anyhow::bail!(
            "misbehavior must either contain equivocation or timestamp monotonicity violation"
        );
    }

    anyhow::ensure!(
        untrusted_misbehavior.client_id == *client_id,
        "misbehaviour is for client {} but the message targets client {}",
        untrusted_misbehavior.client_id,
        client_id,
    );

    // verify that both headers verify for an update client on the last trusted header for
    // client_id
    state.get_client_type(client_id).await?;
    let client_state = state.get_client_state(client_id).await?;

    // NOTE: we are allowing expired clients here. it seems correct to allow expired clients to
    // be frozen on evidence of misbehavior.
    client_is_not_frozen(&client_state)?;

    let trusted_client_state = client_state;

    verify_misbehavior_header::<&S, HI>(
        &state,
        &untrusted_misbehavior.client_id,
        &untrusted_misbehavior.header1,
        &trusted_client_state,
    )
    .await?;
    verify_misbehavior_header::<&S, HI>(
        &state,
        &untrusted_misbehavior.client_id,
        &untrusted_misbehavior.header2,
        &trusted_client_state,
    )
    .await?;

    tracing::info!(client_id = ?untrusted_misbehavior.client_id, "received valid misbehavior evidence! freezing client");

    // freeze the client
    Ok(trusted_client_state.with_frozen_height(untrusted_misbehavior.header1.height()))
}

fn client_is_not_frozen(client: &TendermintClientState) -> anyhow::Result<()> {
    if client.is_frozen() {
        Err(anyhow::anyhow!("client is frozen"))
    } else {
        Ok(())
    }
}

async fn verify_misbehavior_header<S: StateRead, HI: HostInterface>(
    state: S,
    client_id: &ClientId,
    mb_header: &TendermintHeader,
    trusted_client_state: &TendermintClientState,
) -> Result<()> {
    let trusted_height = mb_header.trusted_height;
    let last_trusted_consensus_state = state
        .get_verified_consensus_state(&trusted_height, &client_id)
        .await?;

    let trusted_height = trusted_height
        .revision_height()
        .try_into()
        .context("invalid header height")?;

    let trusted_validator_set =
        verify_header_validator_set(mb_header, &last_trusted_consensus_state)?;

    let trusted_state = TrustedBlockState {
        chain_id: &trusted_client_state.chain_id.clone().into(),
        header_time: last_trusted_consensus_state.timestamp,
        height: trusted_height,
        next_validators: trusted_validator_set,
        next_validators_hash: last_trusted_consensus_state.next_validators_hash,
    };

    let untrusted_state = UntrustedBlockState {
        signed_header: &mb_header.signed_header,
        validators: &mb_header.validator_set,
        next_validators: None,
    };

    let options = trusted_client_state.as_light_client_options()?;
    let verifier = ProdVerifier::default();

    let verdict = verifier.verify_misbehaviour_header(
        untrusted_state,
        trusted_state,
        &options,
        HI::get_block_timestamp(&state).await?,
    );

    match verdict {
        Verdict::Success => Ok(()),
        Verdict::NotEnoughTrust(voting_power_tally) => Err(anyhow::anyhow!(
            "not enough trust, voting power tally: {:?}",
            voting_power_tally
        )),
        Verdict::Invalid(detail) => Err(anyhow::anyhow!(
            "could not verify tendermint header: invalid: {:?}",
            detail
        )),
    }
}

fn misbehavior_equivocation_violation(misbehavior: &TendermintMisbehavior) -> bool {
    misbehavior.header1.height() == misbehavior.header2.height()
        && misbehavior.header1.signed_header.commit.block_id.hash
            != misbehavior.header2.signed_header.commit.block_id.hash
}

fn misbehavior_timestamp_monotonicity_violation(misbehavior: &TendermintMisbehavior) -> bool {
    misbehavior.header1.height() < misbehavior.header2.height()
        && misbehavior.header1.signed_header.header.time
            > misbehavior.header2.signed_header.header.time
}

fn misbehavior_is_tendermint(msg: &MsgSubmitMisbehaviour) -> Result<()> {
    if ics02_validation::is_tendermint_misbehavior(&msg.misbehaviour) {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "MsgSubmitMisbehaviour is not tendermint misbehavior"
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::client::ConsensusStateWriteExt as _;
    use cnidarium::{ArcStateDeltaExt, StateDelta};
    use ibc_types::core::client::Height;
    use ibc_types::core::commitment::MerkleRoot;
    use ibc_types::core::connection::ChainId;
    use ibc_types::lightclients::tendermint::{
        client_state::AllowUpdate, consensus_state::ConsensusState, TrustThreshold,
    };
    use penumbra_sdk_sct::component::clock::{EpochManager as _, EpochRead};
    use std::{sync::Arc, time::Duration};
    use tendermint::{
        block::{self, Commit, CommitSig},
        validator, Time,
    };

    struct MockHost {}
    #[async_trait::async_trait]
    impl HostInterface for MockHost {
        async fn get_chain_id<S: StateRead>(_state: S) -> Result<String> {
            Ok("penumbra-1".to_string())
        }
        async fn get_revision_number<S: StateRead>(_state: S) -> Result<u64> {
            Ok(1)
        }
        async fn get_block_height<S: StateRead>(state: S) -> Result<u64> {
            Ok(state.get_block_height().await?)
        }
        async fn get_block_timestamp<S: StateRead>(state: S) -> Result<tendermint::Time> {
            state.get_current_block_timestamp().await
        }
    }

    const NOW: &str = "2026-09-25T00:00:00Z";
    fn ago(secs: u64) -> Time {
        (Time::parse_from_rfc3339(NOW).unwrap() - Duration::from_secs(secs)).unwrap()
    }

    fn hub_client(h: u64) -> TendermintClientState {
        TendermintClientState {
            chain_id: ChainId::from_string("cosmoshub-4"),
            trust_level: TrustThreshold::ONE_THIRD,
            trusting_period: Duration::from_secs(14 * 86400),
            unbonding_period: Duration::from_secs(21 * 86400),
            max_clock_drift: Duration::from_secs(25),
            latest_height: Height::new(4, h).unwrap(),
            proof_specs: vec![ics23::iavl_spec(), ics23::tendermint_spec()],
            upgrade_path: vec!["upgrade".into(), "upgradedIBCState".into()],
            allow_update: AllowUpdate {
                after_expiry: true,
                after_misbehaviour: true,
            },
            frozen_height: None,
        }
    }

    fn signed_header(
        sk: &ed25519_consensus::SigningKey,
        vals: &validator::Set,
        height: u64,
        time: Time,
        app_hash: u8,
    ) -> tendermint::block::signed_header::SignedHeader {
        let header = tendermint::block::Header {
            version: tendermint::block::header::Version { block: 11, app: 0 },
            chain_id: "cosmoshub-4".parse().unwrap(),
            height: height.try_into().unwrap(),
            time,
            last_block_id: None,
            last_commit_hash: None,
            data_hash: None,
            validators_hash: vals.hash(),
            next_validators_hash: vals.hash(),
            consensus_hash: tendermint::Hash::Sha256([0u8; 32]),
            app_hash: vec![app_hash; 32].try_into().unwrap(),
            last_results_hash: None,
            evidence_hash: None,
            proposer_address: vals.validators()[0].address,
        };
        let block_id = block::Id {
            hash: header.hash(),
            part_set_header: block::parts::Header::new(1, tendermint::Hash::Sha256([1u8; 32]))
                .unwrap(),
        };
        let canonical = tendermint::vote::CanonicalVote {
            vote_type: tendermint::vote::Type::Precommit,
            height: header.height,
            round: 0u8.into(),
            block_id: Some(block_id),
            timestamp: Some(time),
            chain_id: header.chain_id.clone(),
        };
        use tendermint_proto::v0_37::types::CanonicalVote as RawCanonicalVote;
        let sign_bytes =
            tendermint_proto::Protobuf::<RawCanonicalVote>::encode_length_delimited_vec(canonical);
        let sig: tendermint::Signature = sk.sign(&sign_bytes).try_into().unwrap();
        let commit = Commit {
            height: header.height,
            round: 0u8.into(),
            block_id,
            signatures: vec![CommitSig::BlockIdFlagCommit {
                validator_address: vals.validators()[0].address,
                timestamp: time,
                signature: Some(sig),
            }],
        };
        tendermint::block::signed_header::SignedHeader::new(header, commit).unwrap()
    }

    #[tokio::test]
    async fn misbehaviour_client_id_mismatch_is_rejected() {
        let mut state = Arc::new(StateDelta::new(()));
        let mut tx = state.try_begin_transaction().unwrap();
        tx.put_block_height(10);
        tx.put_block_timestamp(10u64, Time::parse_from_rfc3339(NOW).unwrap());
        tx.put_epoch_by_height(
            10,
            penumbra_sdk_sct::epoch::Epoch {
                index: 0,
                start_height: 0,
            },
        );

        let target_client: ClientId = "07-tendermint-0".parse().unwrap();
        tx.put_verified_consensus_state::<MockHost>(
            Height::new(4, 1000).unwrap(),
            target_client.clone(),
            ConsensusState::new(
                MerkleRoot { hash: vec![7; 32] },
                ago(3600),
                tendermint::Hash::Sha256([0xAA; 32]),
            ),
        )
        .await
        .unwrap();
        tx.put_client(&target_client, hub_client(1000));

        let sk = ed25519_consensus::SigningKey::from([42u8; 32]);
        let pk = tendermint::PublicKey::from_raw_ed25519(sk.verification_key().as_bytes()).unwrap();
        let info = validator::Info::new(pk, 10u32.into());
        let vals = validator::Set::new(vec![info.clone()], Some(info));
        let other_client: ClientId = "07-tendermint-1".parse().unwrap();
        tx.put_verified_consensus_state::<MockHost>(
            Height::new(4, 50).unwrap(),
            other_client.clone(),
            ConsensusState::new(MerkleRoot { hash: vec![1; 32] }, ago(7200), vals.hash()),
        )
        .await
        .unwrap();
        tx.put_client(&other_client, hub_client(50));
        tx.apply();

        let mk = |app_hash| TendermintHeader {
            signed_header: signed_header(&sk, &vals, 60, ago(3000), app_hash),
            validator_set: vals.clone(),
            trusted_height: Height::new(4, 50).unwrap(),
            trusted_validator_set: vals.clone(),
        };
        let mb = TendermintMisbehavior::new(other_client.clone(), mk(1), mk(2)).unwrap();
        let msg = MsgSubmitMisbehaviour {
            client_id: target_client.clone(),
            misbehaviour: mb.into(),
            signer: "relayer".into(),
        };

        type MockAppHandler = crate::component::client::tests::MockAppHandler;
        msg.check_stateless::<MockAppHandler>().await.unwrap();
        let mut tx = state.try_begin_transaction().unwrap();
        let err = msg
            .try_execute::<_, MockAppHandler, MockHost>(&mut tx)
            .await
            .err()
            .expect("expected client-id mismatch to be rejected");
        assert!(
            err.to_string().contains("targets client"),
            "expected a client-id mismatch rejection, got: {err}"
        );
        tx.apply();

        let target_state = state.get_client_state(&target_client).await.unwrap();
        assert!(
            !target_state.is_frozen(),
            "expected target client to remain unfrozen"
        );
    }
}

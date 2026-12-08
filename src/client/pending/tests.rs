use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use time::OffsetDateTime;

use super::{ManualSigning, OriginEnergyPolicy, PendingTransaction};
use crate::client::Client;
use crate::contracts::AbiEncode;
use crate::domain::account::{Account, AccountResourceUsage};
use crate::domain::address::TronAddress;
use crate::domain::block::{BlockExtention, BlockHeader, RawBlockHeader};
use crate::domain::contract::{
    Contract, ContractType, SmartContract, TriggerSmartContract,
};
use crate::domain::estimate::MissingResource;
use crate::domain::permission::{Key, Permission};
use crate::domain::transaction::{
    RawTransaction, Transaction, TransactionExtention,
};
use crate::domain::trx::{self, Trx};
use crate::domain::{self, Hash32};
use crate::error::Error;
use crate::provider::TxInfoConvError;
use crate::signer::LocalSigner;
use crate::{Result, protocol};

const SIMULATED_ENERGY: i64 = 29_650;

struct EstimateProvider {
    caller: TronAddress,
    origin: TronAddress,
    contract: TronAddress,
    origin_energy: AtomicI64,
    origin_resource_reads: AtomicUsize,
    caller_energy: AtomicI64,
    simulated_energy: AtomicI64,
    simulation_count: AtomicUsize,
    broadcast_count: AtomicUsize,
}

fn estimate_client(
    caller: TronAddress,
) -> eyre::Result<Client<EstimateProvider, LocalSigner>> {
    let origin = "TKGRE6oiU3rEzasue4MsB6sCXXSTx9BAe3".parse()?;
    let contract = "TXYZopYRdj2D9XRtbG411XZZ3kM5VkAeBf".parse()?;
    Ok(Client::builder()
        .provider(EstimateProvider {
            caller,
            origin,
            contract,
            origin_energy: AtomicI64::new(SIMULATED_ENERGY),
            origin_resource_reads: AtomicUsize::new(0),
            caller_energy: AtomicI64::new(0),
            simulated_energy: AtomicI64::new(SIMULATED_ENERGY),
            simulation_count: AtomicUsize::new(0),
            broadcast_count: AtomicUsize::new(0),
        })
        .build())
}

async fn pending_call(
    client: &Client<EstimateProvider, LocalSigner>,
) -> Result<PendingTransaction<'_, EstimateProvider, LocalSigner, ManualSigning>>
{
    let caller = client.provider().caller;
    let transaction = Transaction {
        raw: RawTransaction {
            expiration: OffsetDateTime::now_utc() + time::Duration::minutes(1),
            contract: vec![Contract {
                contract_type: ContractType::TriggerSmartContract(
                    TriggerSmartContract {
                        owner_address: caller,
                        contract_address: client.provider().contract,
                        ..Default::default()
                    },
                ),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    PendingTransaction::new(
        client,
        transaction,
        caller,
        Trx::ZERO,
        Vec::new(),
        true,
    )
    .await
}

#[tokio::test]
async fn repeated_estimate_reads_current_origin_energy() -> eyre::Result<()> {
    let client =
        estimate_client("4140d2cfacf7a3757f7ab8c61dc082e3f15759b768".parse()?)?;
    let pending = pending_call(&client).await?;
    assert_eq!(pending.transaction().raw.fee_limit.to_sun(), 4_447_500);

    let initial = pending.estimate_transaction().await?;
    assert_eq!(initial.will_consume.energy, 0);
    assert!(initial.insufficient.is_none());

    // Model a drop in available Energy. The receipt gives the origin's
    // contribution at execution, not the balance observed at preflight.
    client
        .provider()
        .origin_energy
        .store(23_721, Ordering::Relaxed);

    let updated = pending.estimate_transaction().await?;
    assert_eq!(updated.will_consume.energy, 5_929);
    let insufficient = updated
        .insufficient
        .ok_or_else(|| eyre::eyre!("expected missing Energy"))?;
    assert!(matches!(
        insufficient.missing.as_slice(),
        [MissingResource::Energy {
            available: 0,
            required: 5_929
        }]
    ));
    assert_eq!(insufficient.suggested_trx_topup[0].1.to_sun(), 592_900);
    assert!(matches!(
        pending.validate_unsigned().await,
        Err(Error::InsufficientResources(_))
    ));
    assert_eq!(
        client.provider().simulation_count.load(Ordering::Relaxed),
        1
    );

    Ok(())
}

#[tokio::test]
async fn ignoring_origin_requires_sender_coverage_before_broadcast()
-> eyre::Result<()> {
    let signer = LocalSigner::from_bytes(&[1; 32])?;
    let client = estimate_client(signer.address())?;
    let provider = client.provider();
    let mut pending = pending_call(&client).await?;
    pending.sign(&signer, &()).await?;
    let txid = pending.txid();
    let signed = pending.serialize();

    let pending = pending.with_origin_energy_policy(OriginEnergyPolicy::Ignore);
    assert_eq!(pending.serialize(), signed);
    let state = pending.estimate_transaction().await?;
    assert_eq!(state.will_consume.energy, SIMULATED_ENERGY);
    let insufficient = state
        .insufficient
        .ok_or_else(|| eyre::eyre!("expected missing Energy"))?;
    assert!(matches!(
        insufficient.missing.as_slice(),
        [MissingResource::Energy {
            available: 0,
            required: SIMULATED_ENERGY
        }]
    ));
    assert!(matches!(
        pending.broadcast().await,
        Err(Error::InsufficientResources(_))
    ));
    assert_eq!(provider.broadcast_count.load(Ordering::Relaxed), 0);

    let pending = PendingTransaction::try_deserialize(&client, &signed)?;
    assert_eq!(pending.estimate_transaction().await?.will_consume.energy, 0);
    let origin_reads = provider.origin_resource_reads.load(Ordering::Relaxed);

    provider
        .caller_energy
        .store(SIMULATED_ENERGY, Ordering::Relaxed);
    let pending = pending.with_origin_energy_policy(OriginEnergyPolicy::Ignore);
    assert_eq!(pending.broadcast().await?, txid);
    assert_eq!(provider.broadcast_count.load(Ordering::Relaxed), 1);
    assert_eq!(origin_reads, 1);
    assert_eq!(
        provider.origin_resource_reads.load(Ordering::Relaxed),
        origin_reads
    );
    Ok(())
}

#[tokio::test]
async fn ignoring_origin_checks_fee_limit_against_fresh_simulation()
-> eyre::Result<()> {
    let signer = LocalSigner::from_bytes(&[1; 32])?;
    let client = estimate_client(signer.address())?;
    let provider = client.provider();
    let mut pending = pending_call(&client).await?;
    pending.sign(&signer, &()).await?;
    let pending = pending.with_origin_energy_policy(OriginEnergyPolicy::Ignore);

    provider.simulated_energy.store(45_000, Ordering::Relaxed);
    provider.caller_energy.store(50_000, Ordering::Relaxed);

    let expected_error = |result: Result<_>| {
        assert!(matches!(
            result,
            Err(Error::PreconditionFailed(message))
                if message.contains("permits 44475 Energy") && message.contains("requires 45000 Energy")
        ));
    };
    expected_error(pending.estimate_transaction().await.map(|_| ()));
    expected_error(pending.broadcast().await.map(|_| ()));
    assert_eq!(provider.broadcast_count.load(Ordering::Relaxed), 0);
    Ok(())
}

#[async_trait::async_trait]
impl crate::provider::TronProvider for EstimateProvider {
    async fn transfer_contract(
        &self,
        _: domain::address::TronAddress,
        _: domain::address::TronAddress,
        _: trx::Trx,
    ) -> Result<domain::transaction::TransactionExtention> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn trigger_smart_contract<A: AbiEncode + Send>(
        &self,
        _: TronAddress,
        _: TronAddress,
        _: A,
    ) -> Result<domain::transaction::TransactionExtention> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn broadcast_transaction(
        &self,
        _: domain::transaction::Transaction,
    ) -> Result<()> {
        self.broadcast_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn estimate_energy(
        &self,
        _: domain::contract::TriggerSmartContract,
    ) -> Result<i64> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_account(&self, address: TronAddress) -> Result<Account> {
        assert_eq!(address, self.caller);
        Ok(Account {
            address,
            balance: Trx::from_sun(383_000),
            owner_permission: Permission {
                threshold: 1,
                keys: vec![Key { address, weight: 1 }],
                ..Default::default()
            },
            ..Default::default()
        })
    }
    async fn get_account_resources(
        &self,
        address: TronAddress,
    ) -> Result<AccountResourceUsage> {
        let resources = if address == self.origin {
            self.origin_resource_reads.fetch_add(1, Ordering::Relaxed);
            protocol::AccountResourceMessage {
                energy_limit: self.origin_energy.load(Ordering::Relaxed),
                ..Default::default()
            }
        } else {
            assert_eq!(address, self.caller);
            protocol::AccountResourceMessage {
                free_net_limit: 600,
                energy_limit: self.caller_energy.load(Ordering::Relaxed),
                ..Default::default()
            }
        };
        Ok(resources.into())
    }
    async fn trigger_constant_contract(
        &self,
        call: TriggerSmartContract,
    ) -> Result<TransactionExtention> {
        assert_eq!(call.owner_address, self.caller);
        assert_eq!(call.contract_address, self.contract);
        self.simulation_count.fetch_add(1, Ordering::Relaxed);
        Ok(TransactionExtention {
            transaction: None,
            txid: Hash32::default(),
            constant_result: Vec::new(),
            energy_used: self.simulated_energy.load(Ordering::Relaxed),
            energy_penalty: 0,
            result: None,
            logs: Vec::new(),
            internal_transactions: Vec::new(),
        })
    }
    async fn get_now_block(&self) -> Result<BlockExtention> {
        Ok(BlockExtention {
            transactions: Vec::new(),
            block_header: BlockHeader {
                raw_data: RawBlockHeader {
                    timestamp: OffsetDateTime::UNIX_EPOCH,
                    tx_trie_root: Hash32::default(),
                    parent_hash: Hash32::default(),
                    number: 1,
                    witness_id: 0,
                    witness_address: TronAddress::ZERO,
                    version: 0,
                    account_state_root: Hash32::default(),
                },
                witness_signature: None,
                pq_auth_sig: None,
            },
            blockid: Hash32::default(),
            conversion_errors: Vec::new(),
        })
    }
    async fn account_permission_update(
        &self,
        _: domain::contract::AccountPermissionUpdateContract,
    ) -> Result<domain::transaction::TransactionExtention> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_transaction_by_id(
        &self,
        _: Hash32,
    ) -> Result<domain::transaction::Transaction> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_transaction_info(
        &self,
        _: Hash32,
    ) -> Result<domain::transaction::TransactionInfo> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_transaction_info_by_block_num(
        &self,
        _block_num: i64,
    ) -> Result<
        Vec<
            std::result::Result<
                domain::transaction::TransactionInfo,
                TxInfoConvError,
            >,
        >,
    > {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_solid_block_number(&self) -> Result<i64> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn chain_parameters(&self) -> Result<HashMap<String, i64>> {
        Ok(HashMap::from([
            ("getEnergyFee".into(), 100),
            ("getTransactionFee".into(), 1_000),
        ]))
    }
    async fn freeze_balance(
        &self,
        _: domain::contract::FreezeBalanceV2Contract,
    ) -> Result<domain::transaction::TransactionExtention> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn unfreeze_balance(
        &self,
        _: domain::contract::UnfreezeBalanceV2Contract,
    ) -> Result<domain::transaction::TransactionExtention> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_reward(&self, _address: TronAddress) -> Result<Trx> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_delegated_resource(
        &self,
        _: TronAddress,
        _: TronAddress,
    ) -> Result<Vec<domain::account::DelegatedResource>> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_delegated_resource_account(
        &self,
        _: TronAddress,
    ) -> Result<domain::account::DelegatedResourceAccountIndex> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_block_by_number(
        &self,
        _block_num: i64,
    ) -> Result<domain::block::BlockExtention> {
        unimplemented!("RPC outside the estimate fixture")
    }
    async fn get_contract(
        &self,
        address: TronAddress,
    ) -> Result<SmartContract> {
        assert_eq!(address, self.contract);
        Ok(SmartContract {
            origin_address: self.origin,
            contract_address: self.contract,
            origin_energy_limit: 1_000_000_000,
            ..Default::default()
        })
    }
}

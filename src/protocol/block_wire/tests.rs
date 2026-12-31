use super::*;
use crate::contracts::token::usdt::Usdt;
use crate::contracts::trc20::{Trc20, Trc20Call};
use crate::contracts::{AbiEncode, TryFromData};
use crate::domain::contract::ContractType;
use crate::domain::transaction::ContractResult;
use crate::domain::{RecoverableSignature, address::TronAddress};
use crate::protocol::{self, transaction};

fn bytes_field(dst: &mut Vec<u8>, tag: u32, payload: &[u8]) {
    encode_key(tag, WireType::LengthDelimited, dst);
    encode_varint(payload.len() as u64, dst);
    dst.extend_from_slice(payload);
}

fn wrong_wire(dst: &mut Vec<u8>, tag: u32, expected: WireType) {
    if expected == WireType::Varint {
        bytes_field(dst, tag, &[1]);
    } else {
        encode_key(tag, WireType::Varint, dst);
        encode_varint(1, dst);
    }
}

fn raw() -> transaction::Raw {
    transaction::Raw {
        ref_block_bytes: vec![0x49, 0x1c],
        ref_block_hash: vec![0; 8],
        timestamp: 1_798_708_044_000,
        fee_limit: 100_000,
        ..Default::default()
    }
}

fn transaction(original_raw: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes_field(&mut bytes, 1, original_raw);
    bytes
}

fn wrap(bytes: Vec<u8>, txid: impl Into<Vec<u8>>) -> Vec<u8> {
    TransactionEnvelope {
        transaction: Some(bytes),
        txid: txid.into(),
        ..Default::default()
    }
    .encode_to_vec()
}

fn fixture_with_neighbors(
    target: Vec<u8>,
) -> crate::Result<domain::block::BlockExtention> {
    let mut neighbor = raw();
    neighbor.ref_block_num = 1;
    let first = wrap(transaction(&neighbor.encode_to_vec()), vec![]);
    neighbor.ref_block_num = 3;
    let last = wrap(transaction(&neighbor.encode_to_vec()), vec![]);
    let block = BlockWire {
        block_header: Some(BlockHeader {
            raw_data: Some(protocol::block_header::Raw {
                number: 89344284,
                witness_address: TronAddress::ZERO.as_bytes().to_vec(),
                tx_trie_root: vec![0; 32],
                parent_hash: vec![0; 32],
                account_state_root: vec![0; 32],
                ..Default::default()
            }),
            ..Default::default()
        }),
        transactions: vec![first, target, last],
        ..Default::default()
    };
    let block: domain::block::BlockExtention =
        BlockWire::decode(block.encode_to_vec().as_slice())?.try_into()?;
    assert_eq!(block.block_header.raw_data.number, 89344284);
    let mut neighbors = block
        .transactions
        .iter()
        .filter_map(|tx| tx.transaction.as_ref());
    assert_eq!(neighbors.next().map(|tx| tx.raw.ref_block_num), Some(1));
    assert_eq!(neighbors.last().map(|tx| tx.raw.ref_block_num), Some(3));
    Ok(block)
}

#[test]
fn historical_blocks_match_every_wallet_txid() -> crate::Result<()> {
    for (number, count, raw, ids) in [
        (
            89344284,
            482,
            include_bytes!("../fixtures/89344284.bin").as_slice(),
            include_str!("../fixtures/89344284.txids"),
        ),
        (
            89344314,
            441,
            include_bytes!("../fixtures/89344314.bin").as_slice(),
            include_str!("../fixtures/89344314.txids"),
        ),
    ] {
        let wire = BlockWire::decode(raw)?;
        let block: domain::block::BlockExtention = wire.clone().try_into()?;
        assert_eq!(block.block_header.raw_data.number, number);
        assert!(
            block.conversion_errors.is_empty(),
            "{:?}",
            block.conversion_errors
        );
        assert_eq!(block.transactions.len(), count);
        let got: Vec<_> = block
            .transactions
            .iter()
            .map(|tx| hex::encode(tx.txid))
            .collect();
        assert_eq!(got, ids.lines().collect::<Vec<_>>());

        // The signatures from the wire are kept even when Raw was sanitized.
        for (envelope, decoded) in
            wire.transactions.iter().zip(&block.transactions)
        {
            let envelope = TransactionEnvelope::decode(envelope.as_slice())?;
            let original = envelope
                .transaction
                .ok_or(ProtoConvError::Missing("fixture transaction"))?;
            let mut signatures = Vec::new();
            visit_fields(&original, |tag, wire, _, payload| {
                if tag == 2 && wire == WireType::LengthDelimited {
                    signatures.push(payload.to_vec());
                }
                Ok(())
            })?;
            let decoded = decoded.transaction.as_ref().ok_or(
                ProtoConvError::Missing("decoded fixture transaction"),
            )?;
            let expected = signatures
                .iter()
                .map(|wire| RecoverableSignature::try_from(wire.as_slice()))
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(decoded.signature, expected);
        }
    }
    Ok(())
}

#[test]
fn wrong_wire_type_in_each_raw_field_leaves_other_transactions_intact()
-> crate::Result<()> {
    use WireType::{LengthDelimited, Varint};
    for (tag, wire) in [
        (1, LengthDelimited),
        (3, Varint),
        (4, LengthDelimited),
        (8, Varint),
        (9, LengthDelimited),
        (10, LengthDelimited),
        (11, LengthDelimited),
        (12, LengthDelimited),
        (14, Varint),
        (18, Varint),
    ] {
        let mut original = raw().encode_to_vec();
        wrong_wire(&mut original, tag, wire);
        let block =
            fixture_with_neighbors(wrap(transaction(&original), vec![]))?;
        assert!(
            block.conversion_errors.is_empty(),
            "field {tag}: {:?}",
            block.conversion_errors
        );
        assert_eq!(block.transactions.len(), 3, "field {tag}");
        assert_eq!(
            block.transactions[1].txid.as_ref(),
            &<[u8; 32]>::from(Sha256::digest(original))
        );
    }
    Ok(())
}

#[test]
fn invalid_transactions_are_isolated_and_report_the_original_txid()
-> crate::Result<()> {
    let txid = [0x42; 32];
    let mut truncated = transaction(&raw().encode_to_vec());
    truncated.pop();
    for invalid in [truncated, vec![0xff; 4], vec![]] {
        let block = fixture_with_neighbors(wrap(invalid, txid))?;
        assert_eq!(block.transactions.len(), 2);
        assert_eq!(block.conversion_errors.len(), 1);
        assert_eq!(block.conversion_errors[0].0.as_ref(), txid);
    }
    Ok(())
}

#[test]
fn successful_trc20_transfer_survives_wrong_wire_types() -> eyre::Result<()> {
    use WireType::{LengthDelimited, Varint};
    let owner = TronAddress::ZERO;
    let token: TronAddress = "TXYZopYRdj2D9XRtbG411XZZ3kM5VkAeBf".parse()?;
    let mut recipient_bytes = [0x23; 21];
    recipient_bytes[0] = 0x41;
    let recipient = TronAddress::new(recipient_bytes)?;
    let expected_amount = Usdt::try_from_value(15_000_000u64)?;
    let call = protocol::TriggerSmartContract {
        owner_address: owner.as_bytes().to_vec(),
        contract_address: token.as_bytes().to_vec(),
        data: Trc20::transferCall {
            recipient,
            amount: expected_amount,
        }
        .encode(),
        ..Default::default()
    };
    let mut parameter = prost_types::Any {
        type_url: "type.googleapis.com/protocol.TriggerSmartContract".into(),
        value: call.encode_to_vec(),
    }
    .encode_to_vec();
    for tag in [1, 2] {
        wrong_wire(&mut parameter, tag, LengthDelimited);
    }
    let mut contract = transaction::Contract {
        r#type: transaction::contract::ContractType::TriggerSmartContract
            as i32,
        ..Default::default()
    }
    .encode_to_vec();
    bytes_field(&mut contract, 2, &parameter);
    for (tag, wire) in [
        (1, Varint),
        (2, LengthDelimited),
        (3, LengthDelimited),
        (4, LengthDelimited),
        (5, Varint),
    ] {
        wrong_wire(&mut contract, tag, wire);
    }

    for tag in [14, 18] {
        // Replace, rather than duplicate, the selected scalar field.
        let mut sample = raw();
        if tag == 14 {
            sample.timestamp = 0;
        } else {
            sample.fee_limit = 0;
        }
        let mut original = sample.encode_to_vec();
        bytes_field(&mut original, 11, &contract);
        wrong_wire(&mut original, tag, Varint);
        let mut wire = transaction(&original);
        let status = transaction::Result {
            contract_ret: transaction::result::ContractResult::Success as i32,
            ..Default::default()
        };
        bytes_field(&mut wire, 5, &status.encode_to_vec());
        for tag in [1, 2, 5, 6] {
            wrong_wire(&mut wire, tag, LengthDelimited);
        }

        let block = fixture_with_neighbors(wrap(wire, vec![]))?;
        assert!(
            block.conversion_errors.is_empty(),
            "{:?}",
            block.conversion_errors
        );
        assert_eq!(block.transactions.len(), 3);
        let tx = block.transactions[1]
            .transaction
            .as_ref()
            .ok_or_else(|| eyre::eyre!("missing transfer"))?;
        assert_eq!(tx.result[0].contract_ret, ContractResult::Success);
        let ContractType::TriggerSmartContract(ref call) =
            tx.raw.contract[0].contract_type
        else {
            eyre::bail!("wrong contract type");
        };
        let Ok(Trc20Call::<Usdt>::Transfer(transfer)) =
            Trc20Call::try_from_data(&call.data.clone().to_bytes_vec())
        else {
            eyre::bail!("not a TRC20 transfer");
        };
        assert_eq!(transfer.recipient, recipient);
        assert_eq!(transfer.amount, expected_amount);
    }
    Ok(())
}

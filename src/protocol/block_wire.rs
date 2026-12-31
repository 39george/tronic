use prost::Message;
use prost::encoding::{
    DecodeContext, WireType, decode_key, decode_varint, encode_key,
    encode_varint, skip_field,
};
use sha2::{Digest, Sha256};

use super::transaction_info::Log;
use super::{
    BlockHeader, InternalTransaction, ProtoConvError, Return, Transaction,
    TransactionExtention,
};
use crate::domain::{self, Hash32};

// Length-delimited messages have the same wire format as bytes. Delay
// decoding each transaction envelope until after decoding the block.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct BlockWire {
    #[prost(bytes, repeated, tag = "1")]
    transactions: Vec<Vec<u8>>,
    #[prost(message, optional, tag = "2")]
    pub(crate) block_header: Option<BlockHeader>,
    #[prost(bytes, tag = "3")]
    blockid: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct TransactionEnvelope {
    #[prost(bytes, optional, tag = "1")]
    transaction: Option<Vec<u8>>,
    #[prost(bytes, tag = "2")]
    txid: Vec<u8>,
    #[prost(bytes, repeated, tag = "3")]
    constant_result: Vec<Vec<u8>>,
    #[prost(message, optional, tag = "4")]
    result: Option<Return>,
    #[prost(int64, tag = "5")]
    energy_used: i64,
    #[prost(message, repeated, tag = "6")]
    logs: Vec<Log>,
    #[prost(message, repeated, tag = "7")]
    internal_transactions: Vec<InternalTransaction>,
    #[prost(int64, tag = "8")]
    energy_penalty: i64,
}

impl TryFrom<BlockWire> for domain::block::BlockExtention {
    type Error = ProtoConvError;

    fn try_from(block: BlockWire) -> Result<Self, Self::Error> {
        let block_header = block
            .block_header
            .ok_or(ProtoConvError::Missing("block header"))?
            .try_into()?;
        let mut transactions = Vec::with_capacity(block.transactions.len());
        let mut conversion_errors = Vec::new();
        for bytes in block.transactions {
            match decode_transaction(&bytes) {
                Ok(transaction) => transactions.push(transaction),
                Err(error) => conversion_errors.push(error),
            }
        }
        Ok(Self {
            block_header,
            blockid: block.blockid.try_into().unwrap_or_default(),
            transactions,
            conversion_errors,
        })
    }
}

fn decode_transaction(
    bytes: &[u8],
) -> Result<domain::transaction::TransactionExtention, (Hash32, ProtoConvError)>
{
    let mut txid = Hash32::default();
    let result = (|| {
        let envelope =
            TransactionEnvelope::decode(bytes).map_err(decode_error)?;
        txid = envelope.txid.as_slice().try_into().unwrap_or_default();
        let original = envelope
            .transaction
            .ok_or(ProtoConvError::Missing("transaction"))?;

        // Compute identity before dropping unknown fields. Hash all raw_data
        // segments in wire order, as singular protobuf messages can be merged.
        let mut digest = Sha256::new();
        let mut has_raw = false;
        visit_fields(&original, |tag, wire, _, payload| {
            if tag == 1 && wire == WireType::LengthDelimited {
                digest.update(payload);
                has_raw = true;
            }
            Ok(())
        })?;
        if !has_raw {
            return Err(ProtoConvError::Missing("raw_data"));
        }
        txid = <[u8; 32]>::from(digest.finalize()).into();

        let transaction = match Transaction::decode(original.as_slice()) {
            Ok(transaction) => transaction,
            Err(_) => {
                let cleaned = sanitize(&original, Schema::Transaction)?;
                Transaction::decode(cleaned.as_slice()).map_err(decode_error)?
            }
        };
        TransactionExtention {
            transaction: Some(transaction),
            txid: txid.into(),
            constant_result: envelope.constant_result,
            result: envelope.result,
            energy_used: envelope.energy_used,
            logs: envelope.logs,
            internal_transactions: envelope.internal_transactions,
            energy_penalty: envelope.energy_penalty,
        }
        .try_into()
    })();
    result.map_err(|error| (txid, error))
}

fn decode_error(error: impl std::fmt::Display) -> ProtoConvError {
    ProtoConvError::BadParameter(format!("block transaction protobuf: {error}"))
}

fn visit_fields(
    mut bytes: &[u8],
    mut visit: impl FnMut(u32, WireType, &[u8], &[u8]) -> Result<(), ProtoConvError>,
) -> Result<(), ProtoConvError> {
    while !bytes.is_empty() {
        let field_start = bytes;
        let (tag, wire) = decode_key(&mut bytes).map_err(decode_error)?;
        let payload = if wire == WireType::LengthDelimited {
            let len = usize::try_from(
                decode_varint(&mut bytes).map_err(decode_error)?,
            )
            .map_err(|_| decode_error("invalid field length"))?;
            let payload = bytes.get(..len).ok_or_else(|| {
                decode_error("truncated length-delimited field")
            })?;
            bytes = &bytes[len..];
            payload
        } else {
            skip_field(wire, tag, &mut bytes, DecodeContext::default())
                .map_err(decode_error)?;
            &[]
        };
        visit(
            tag,
            wire,
            &field_start[..field_start.len() - bytes.len()],
            payload,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Schema {
    Transaction,
    Raw,
    Contract,
    Any,
}

impl Schema {
    // All fields in these four messages. A field with a different wire type
    // is unknown to the typed message, just as it is to Java Protobuf.
    fn field(self, tag: u32) -> Option<(WireType, Option<Self>)> {
        use Schema::*;
        use WireType::{LengthDelimited, Varint};
        Some(match (self, tag) {
            (Transaction, 1) => (LengthDelimited, Some(Raw)),
            (Raw, 11) => (LengthDelimited, Some(Contract)),
            (Contract, 2) => (LengthDelimited, Some(Any)),
            (Transaction, 2 | 5 | 6)
            | (Raw, 1 | 4 | 9 | 10 | 12)
            | (Contract, 3 | 4)
            | (Any, 1 | 2) => (LengthDelimited, None),
            (Raw, 3 | 8 | 14 | 18) | (Contract, 1 | 5) => (Varint, None),
            _ => return None,
        })
    }
}

fn sanitize(bytes: &[u8], schema: Schema) -> Result<Vec<u8>, ProtoConvError> {
    let mut cleaned = Vec::with_capacity(bytes.len());
    visit_fields(bytes, |tag, wire, encoded, payload| {
        if let Some((expected, child)) = schema.field(tag)
            && wire == expected
        {
            if let Some(child) = child {
                let nested = sanitize(payload, child)?;
                encode_key(tag, wire, &mut cleaned);
                encode_varint(nested.len() as u64, &mut cleaned);
                cleaned.extend(nested);
            } else {
                cleaned.extend_from_slice(encoded);
            }
        }
        Ok(())
    })?;
    Ok(cleaned)
}

#[cfg(test)]
mod tests;

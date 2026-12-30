use std::collections::BTreeMap;

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use serial_codec::sms::{
    gsm7::{self, Tables},
    hex_encode,
    pdu::{self, Alphabet, IEI_CONCAT_8, IEI_CONCAT_16, Tpdu, Udh},
    ucs2,
};

// Sequence numbers identify parts within a group. The reference width
// distinguishes an 8-bit reference from a 16-bit one with the same value.
#[derive(Hash, Eq, PartialEq)]
pub struct Group {
    sender: String,
    reference: Option<u16>,
    wide: bool,
    pub total: u8,
}

pub struct Segment {
    pub seq: u8,
    date: Option<String>,
    alphabet: Alphabet,
    tables: Tables,
    payload: Vec<u8>,
}

pub fn decode(pdu: &str) -> Result<(Group, Segment)> {
    let Tpdu::Deliver(sms) = pdu::decode_hex(pdu)?.tpdu else {
        bail!("expected SMS-DELIVER");
    };
    let header = sms.user_data.udh.as_ref();
    let concat = header.and_then(Udh::concat);
    if let Some(h) = header {
        // The codec treats an invalid sequence number like an absent header.
        // Don't deliver a malformed fragment as a complete standalone SMS.
        let count = h
            .ies
            .iter()
            .filter(|ie| matches!(ie.id, IEI_CONCAT_8 | IEI_CONCAT_16))
            .count();
        ensure!(
            count == usize::from(concat.is_some()),
            "invalid multipart header"
        );
    }

    let group = Group {
        sender: sms.originator.to_string(),
        reference: concat.map(|c| c.reference),
        wide: concat.is_some_and(|c| c.ref_16bit),
        total: concat.map_or(1, |c| c.total),
    };
    let part = Segment {
        seq: concat.map_or(1, |c| c.seq),
        date: sms.scts.map(|t| t.to_string()),
        alphabet: if sms.dcs.compressed {
            Alphabet::Bit8
        } else {
            sms.dcs.alphabet
        },
        tables: header.map_or(Tables::DEFAULT, Udh::tables),
        payload: sms.user_data.payload,
    };
    Ok((group, part))
}

impl Segment {
    fn same_encoding(&self, other: &Self) -> bool {
        self.alphabet == other.alphabet && self.tables == other.tables
    }

    pub fn same_data(&self, other: &Self) -> bool {
        self.same_encoding(other) && self.payload == other.payload
    }

    fn render(&self, bytes: &[u8]) -> String {
        match self.alphabet {
            Alphabet::Gsm7 => gsm7::decode(bytes, self.tables),
            Alphabet::Ucs2 => ucs2::decode(bytes),
            Alphabet::Bit8 => hex_encode(bytes),
        }
    }
}

impl Group {
    /// Render one SMS, including gaps in a partial multipart message.
    pub fn payload(&self, parts: &BTreeMap<u8, Segment>, receiver: Option<&str>) -> Value {
        let date = parts
            .get(&1)
            .and_then(|part| part.date.as_ref())
            .or_else(|| parts.values().filter_map(|p| p.date.as_ref()).min());
        let mut missing = Vec::new();
        let mut bytes = Vec::new();
        let mut content = String::new();
        for seq in 1..=self.total {
            let Some(part) = parts.get(&seq) else {
                missing.push(seq);
                content.push_str(&format!("<MISSING PART #{seq}>"));
                continue;
            };
            bytes.extend_from_slice(&part.payload);
            // A UTF-16 surrogate pair or GSM escape can cross a segment boundary.
            if seq < self.total
                && parts
                    .get(&(seq + 1))
                    .is_some_and(|next| part.same_encoding(next))
            {
                continue;
            }
            content.push_str(&part.render(&bytes));
            bytes.clear();
        }

        let mut body = json!({
            "date": date,
            "sender": self.sender,
            "receiver": receiver,
            "content": content,
        });
        if let Some(reference) = self.reference {
            body["multipart"] = json!({
                "reference": format!("{reference}-{}", self.total),
                "parts_count": self.total,
                "received_parts": parts.keys().collect::<Vec<_>>(),
                "missing_parts": missing,
                "complete": missing.is_empty(),
            });
        } else {
            body["partial"] = false.into();
        }
        body
    }
}

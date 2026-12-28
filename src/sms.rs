use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use serial_codec::sms::{
    gsm7::{self, Tables},
    hex_encode,
    pdu::{self, Alphabet, Concat, IEI_CONCAT_8, IEI_CONCAT_16, Tpdu, Udh},
    ucs2,
};

pub struct Segment {
    pub sender: String,
    pub concat: Option<Concat>,
    date: Option<String>,
    alphabet: Alphabet,
    tables: Tables,
    payload: Vec<u8>,
}

pub fn decode(pdu: &str) -> Result<Segment> {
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

    Ok(Segment {
        sender: sms.originator.to_string(),
        concat,
        date: sms.scts.map(|t| t.to_string()),
        alphabet: if sms.dcs.compressed {
            Alphabet::Bit8
        } else {
            sms.dcs.alphabet
        },
        tables: header.map_or(Tables::DEFAULT, Udh::tables),
        payload: sms.user_data.payload,
    })
}

impl Segment {
    pub fn same_data(&self, other: &Self) -> bool {
        self.alphabet == other.alphabet
            && self.tables == other.tables
            && self.payload == other.payload
    }

    fn render(&self, bytes: &[u8]) -> String {
        match self.alphabet {
            Alphabet::Gsm7 => gsm7::decode(bytes, self.tables),
            Alphabet::Ucs2 => ucs2::decode(bytes),
            Alphabet::Bit8 => hex_encode(bytes),
        }
    }
}

/// Build the webhook body for a single SMS or a complete or expired group.
pub fn payload(parts: &[Segment], receiver: Option<&str>) -> Result<Value> {
    let first = parts.first().context("empty SMS group")?;
    let Some(group) = first.concat else {
        ensure!(parts.len() == 1, "unexpected additional SMS parts");
        return Ok(json!({
            "date": first.date,
            "sender": first.sender,
            "receiver": receiver,
            "content": first.render(&first.payload),
            "partial": false,
        }));
    };

    let mut slots = vec![None; usize::from(group.total)];
    for part in parts {
        let c = part.concat.context("missing multipart header")?;
        ensure!(
            first.sender == part.sender
                && c == (Concat {
                    seq: c.seq,
                    ..group
                }),
            "mixed SMS groups"
        );
        let slot = &mut slots[usize::from(c.seq) - 1];
        ensure!(slot.replace(part).is_none(), "duplicate SMS part");
    }
    let date = slots[0]
        .and_then(|part| part.date.as_ref())
        .or_else(|| parts.iter().filter_map(|p| p.date.as_ref()).min());

    let mut received = Vec::new();
    let mut missing = Vec::new();
    let mut bytes = Vec::new();
    let mut content = String::new();
    for seq in 1..=group.total {
        let Some(part) = slots[usize::from(seq) - 1] else {
            missing.push(seq);
            content.push_str(&format!("<MISSING PART #{seq}>"));
            continue;
        };
        received.push(seq);
        bytes.extend_from_slice(&part.payload);
        // A UTF-16 surrogate pair or GSM escape can cross a segment boundary.
        // Decode each uninterrupted run of the same encoding together.
        if let Some(Some(next)) = slots.get(usize::from(seq))
            && next.alphabet == part.alphabet
            && next.tables == part.tables
        {
            continue;
        }
        content.push_str(&part.render(&bytes));
        bytes.clear();
    }

    Ok(json!({
        "date": date,
        "sender": first.sender,
        "receiver": receiver,
        "content": content,
        "multipart": {
            "reference": format!("{}-{}", group.reference, group.total),
            "parts_count": group.total,
            "received_parts": received,
            "missing_parts": missing,
            "complete": missing.is_empty(),
        },
    }))
}

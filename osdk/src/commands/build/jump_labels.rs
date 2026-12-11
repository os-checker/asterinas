// SPDX-License-Identifier: MPL-2.0

//! Validate runtime jump-label records against the linked x86_64 kernel.

use std::{error::Error, fs, path::Path};

use iced_x86::{Decoder, DecoderOptions, Instruction};
use object::{Architecture, Endianness, Object, ObjectSection, read::elf::ElfFile64};

const RECORD_SIZE: usize = 12;
const NOP5: [u8; 5] = [0x0f, 0x1f, 0x44, 0x00, 0x00];
const JMP_REL32: u8 = 0xe9;

pub(super) fn check_x86_jump_labels(path: &Path) -> Result<usize, Box<dyn Error>> {
    let data = fs::read(path)?;
    let elf = ElfFile64::<Endianness>::parse(data.as_slice())?;
    if elf.architecture() != Architecture::X86_64 || !elf.is_little_endian() {
        return Err("expected a little-endian ELF64 x86_64 kernel".into());
    }

    let Some(table) = elf.section_by_name(".code_patch_branches") else {
        return Ok(0);
    };
    let records = table.data()?;
    if records.len() as u64 != table.size() || records.len() % RECORD_SIZE != 0 {
        return Err("malformed jump-label table".into());
    }
    if records.is_empty() {
        return Ok(0);
    }

    let text = elf.section_by_name(".text").ok_or("missing .text")?;
    let sites = elf
        .section_by_name(".log_sites")
        .ok_or("missing .log_sites")?;
    let code = text.data()?;
    let mut slots = Vec::new();
    for (index, record) in records.chunks_exact(RECORD_SIZE).enumerate() {
        let [slot, target, key] = std::array::from_fn(|field| {
            let offset = field * size_of::<i32>();
            table
                .address()
                .checked_add((index * RECORD_SIZE + offset) as u64)?
                .checked_add_signed(read_rel32(&record[offset..]) as i64)
        });
        let (Some(slot), Some(target), Some(key)) = (slot, target, key) else {
            return Err(format!("entry {index}: relative address overflow").into());
        };
        let slot_offset = slot
            .checked_sub(text.address())
            .and_then(|offset| usize::try_from(offset).ok());
        let Some(bytes) = slot_offset.and_then(|offset| code.get(offset..)?.get(..NOP5.len()))
        else {
            return Err(format!("entry {index}: slot is outside .text").into());
        };
        if !in_section(target, text.address(), text.size()) {
            return Err(format!("entry {index}: target is outside .text").into());
        }
        if !in_section(key, sites.address(), sites.size()) {
            return Err(format!("entry {index}: key is outside .log_sites").into());
        }
        if bytes[0] == JMP_REL32 {
            let destination = slot
                .checked_add(NOP5.len() as u64)
                .and_then(|next_ip| next_ip.checked_add_signed(read_rel32(&bytes[1..]) as i64));
            if destination != Some(target) {
                return Err(format!("entry {index}: JMP target does not match table").into());
            }
        } else if bytes != NOP5 {
            return Err(format!("entry {index}: expected NOP5 or JMP rel32 at {slot:#x}").into());
        }
        slots.push((slot, index));
    }

    // Decode from the start of .text so an opcode embedded in another
    // instruction cannot be mistaken for a patch slot.
    slots.sort_unstable();
    let mut decoder = Decoder::with_ip(64, code, text.address(), DecoderOptions::NONE);
    let mut instruction = Instruction::default();
    for &(slot, index) in &slots {
        while decoder.can_decode() && (instruction.len() == 0 || instruction.ip() < slot) {
            decoder.decode_out(&mut instruction);
        }
        if instruction.ip() != slot || instruction.len() != NOP5.len() || instruction.is_invalid() {
            return Err(format!("entry {index}: no five-byte instruction at {slot:#x}").into());
        }
    }
    Ok(slots.len())
}

fn in_section(address: u64, start: u64, size: u64) -> bool {
    address
        .checked_sub(start)
        .is_some_and(|offset| offset < size)
}

fn read_rel32(bytes: &[u8]) -> i32 {
    i32::from_le_bytes(bytes[..size_of::<i32>()].try_into().unwrap())
}

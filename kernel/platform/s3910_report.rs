//! Pure parser for Synaptics S3910/TCM touch report bytecode.
//!
//! The report configuration is a small bytecode program fetched with
//! GET_TOUCH_REPORT_CONFIG (0x25). It describes how to unpack a REPORT_TOUCH
//! payload into object status/X/Y fields. The parser is kept free of MMIO and
//! evdev side effects so the same code can be unit-tested on the host.

pub const MAX_OBJECTS: usize = 10;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ParsedTouch {
    pub count: usize,
    pub points: [(u16, u16); MAX_OBJECTS],
}

/// Reads `bits` (1..=32) starting at an arbitrary bit offset, LSB first.
pub fn report_bits(report: &[u8], offset: usize, bits: usize) -> u32 {
    if bits == 0 || bits > 32 || offset + bits > report.len() * 8 {
        return 0;
    }
    let mut output = 0u32;
    let mut remaining = bits;
    let mut bit_offset = offset % 8;
    let mut byte_offset = offset / 8;
    while remaining > 0 {
        let mut byte = report[byte_offset] >> bit_offset;
        let available = 8 - bit_offset;
        let take = available.min(remaining);
        let mask = 0xFFu8 >> (8 - take);
        byte &= mask;
        output |= (byte as u32) << (bits - remaining);
        bit_offset = 0;
        byte_offset += 1;
        remaining -= take;
    }
    output
}

/// Parses one REPORT_TOUCH payload through `cfg`, clamps coordinates to the
/// panel bounds and returns active contacts (status 1 = touch, 2 = hover) in
/// object order. `max_x`/`max_y` are panel dimensions (coordinates max-1).
pub fn parse_report(cfg: &[u8], payload: &[u8], max_x: u32, max_y: u32) -> ParsedTouch {
    let mut result = ParsedTouch {
        count: 0,
        points: [(0, 0); MAX_OBJECTS],
    };
    if cfg.is_empty() {
        return result;
    }
    let max_objects = MAX_OBJECTS;
    let mut status = [0u8; MAX_OBJECTS];
    let mut xs = [0u32; MAX_OBJECTS];
    let mut ys = [0u32; MAX_OBJECTS];

    let mut idx = 0usize;
    let mut offset = 0usize;
    let mut obj = 0usize;
    let mut next = 0usize;
    let mut objects = 0u32;
    let mut end_foreach = 0usize;
    let mut active_only = false;
    let mut active_objects = 0u32;
    let mut num_active_objects = false;
    let mut count = 0usize;
    while idx < cfg.len() && count < 4096 {
        count += 1;
        let code = cfg[idx];
        idx += 1;
        match code {
            0 => break, // TOUCH_END
            1 => {
                obj = 0;
                next = idx;
                active_only = true;
            }
            2 => {
                obj = 0;
                next = idx;
                active_only = false;
            }
            3 => {
                end_foreach = idx;
                if active_only {
                    if num_active_objects {
                        objects += 1;
                        if objects < active_objects {
                            idx = next;
                        }
                    } else if offset < payload.len() * 8 {
                        idx = next;
                    }
                } else {
                    obj += 1;
                    if obj < max_objects {
                        idx = next;
                    }
                }
            }
            4 => {
                offset = (offset + 7) / 8 * 8;
            }
            _ => {
                if idx >= cfg.len() {
                    break;
                }
                let bits = cfg[idx] as usize;
                idx += 1;
                let value = report_bits(payload, offset, bits);
                offset += bits;
                match code {
                    6 => obj = (value as usize).min(max_objects - 1),
                    7 => status[obj] = value as u8,
                    8 => xs[obj] = value,
                    9 => ys[obj] = value,
                    24 => {
                        active_objects = value;
                        num_active_objects = true;
                        if value == 0 && end_foreach != 0 {
                            idx = end_foreach;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let limit_x = max_x.saturating_sub(1);
    let limit_y = max_y.saturating_sub(1);
    for index in 0..max_objects {
        if status[index] != 1 && status[index] != 2 {
            continue;
        }
        let x = xs[index].min(limit_x) as u16;
        let y = ys[index].min(limit_y) as u16;
        result.points[result.count] = (x, y);
        result.count += 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_read_across_byte_boundaries() {
        // 0b10110011 0b01011100: bits 3..8 = 00110 (6), next 7 bits = ...
        let data = [0b1011_0011u8, 0b0101_1100];
        assert_eq!(report_bits(&data, 0, 4), 0b0011);
        // LSB-first: low nibble of byte 0 becomes the low nibble of output.
        assert_eq!(report_bits(&data, 4, 8), 0xCB);
        assert_eq!(report_bits(&data, 3, 5), 0b10110);
        assert_eq!(report_bits(&data, 8, 4), 0b1100);
        // Out of range reads fail closed to zero.
        assert_eq!(report_bits(&data, 14, 4), 0);
        assert_eq!(report_bits(&data, 15, 2), 0);
        assert_eq!(report_bits(&data, 0, 0), 0);
        assert_eq!(report_bits(&data, 0, 33), 0);
    }

    #[test]
    fn parses_two_touches_and_clamps_to_panel() {
        // FIELDS: status:2, x:12, y:12 repeated for two objects (FOREACH_ALL).
        let cfg = [
            2,            // FOREACH_ALL
            7, 2,         // status
            8, 12,        // x
            9, 12,        // y
            3,            // END_FOREACH
            0,            // END
        ];
        // status=1, x=1240 (clamped to 1239), y=2772 (clamped to 2771)
        // status=2 (hover), x=10, y=20
        let mut payload = [0u8; 7];
        let bitstream: u64 = (1u64)
            | (1240u64 << 2)
            | (2772u64 << 14)
            | (2u64 << 26)
            | (10u64 << 28)
            | (20u64 << 40);
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte = (bitstream >> (i * 8)) as u8;
        }
        let parsed = parse_report(&cfg, &payload, 1240, 2772);
        assert_eq!(parsed.count, 2);
        assert_eq!(parsed.points[0], (1239, 2771));
        assert_eq!(parsed.points[1], (10, 20));
    }

    #[test]
    fn empty_or_all_zero_status_yields_no_touch() {
        let cfg = [2, 7, 2, 8, 12, 9, 12, 3, 0];
        let payload = [0u8; 7];
        let parsed = parse_report(&cfg, &payload, 1240, 2772);
        assert_eq!(parsed.count, 0);

        let cfg = [2, 7, 2, 0];
        let parsed = parse_report(&cfg, &payload, 1240, 2772);
        assert_eq!(parsed.count, 0);
    }

    #[test]
    fn foreach_active_with_zero_count_skips_body() {
        // FOREACH_ACTIVE, num_active_objects=0 -> jump to END_FOREACH, then END.
        let cfg = [
            1,            // FOREACH_ACTIVE
            24, 4,        // active count = 0
            7, 2,         // body skipped
            3,            // END_FOREACH
            0,            // END
        ];
        // active count is first 4 bits of payload = 0; remaining body bits
        // would decode status 1 if incorrectly executed.
        let payload = [0xF0u8, 0xFF, 0xFF];
        let parsed = parse_report(&cfg, &payload, 100, 100);
        assert_eq!(parsed.count, 0);
    }

    #[test]
    fn foreach_active_repeats_for_reported_active_count() {
        // Active count (4 bits) precedes FOREACH_ACTIVE; each record carries
        // object index:1, status:2, x:8, y:8.
        let cfg = [
            24, 4,        // TOUCH_NUM_OF_ACTIVE_OBJECTS
            1,            // FOREACH_ACTIVE
            6, 1,         // object index
            7, 2,         // status
            8, 8,         // x
            9, 8,         // y
            3,            // END_FOREACH
            0,            // END
        ];
        let bits: u128 = 2u128
            | (1u128 << 5)
            | (0x11u128 << 7)
            | (0x22u128 << 15)
            | (1u128 << 23)
            | (1u128 << 24)
            | (0x33u128 << 26)
            | (0x44u128 << 34);
        let payload = bits.to_le_bytes();
        let parsed = parse_report(&cfg, &payload, 1000, 1000);
        assert_eq!(parsed.count, 2);
        assert_eq!(parsed.points[0], (0x11, 0x22));
        assert_eq!(parsed.points[1], (0x33, 0x44));
    }

    #[test]
    fn get_object_index_selects_object_slot() {
        // Place a touch into object index 2 from a 2-bit index field.
        let cfg = [
            2,
            6, 2,         // get object index
            7, 2,         // status = 1
            8, 8,         // x
            9, 8,         // y
            3,
            0,
        ];
        let bits: u64 = 2u64 | (1u64 << 2) | (0x40u64 << 4) | (0x50u64 << 12);
        let payload = bits.to_le_bytes();
        let parsed = parse_report(&cfg, &payload, 1000, 1000);
        assert_eq!(parsed.count, 1);
        assert_eq!(parsed.points[0], (0x40, 0x50));
    }

    #[test]
    fn align_code_rounds_offset_to_next_byte() {
        let cfg = [
            2,
            7, 3,         // status 3 bits
            4,            // align to byte
            8, 12,        // x at bit 8
            9, 12,        // y at bit 20
            3,
            0,
        ];
        let bitstream: u64 = (1u64) | (0x123u64 << 8) | (0x456u64 << 20);
        let payload = bitstream.to_le_bytes();
        let parsed = parse_report(&cfg, &payload, 2000, 2000);
        assert_eq!(parsed.count, 1);
        assert_eq!(parsed.points[0], (0x123, 0x456));
    }
}

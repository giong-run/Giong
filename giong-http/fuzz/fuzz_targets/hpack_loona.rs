//! Differential: giong-http's HPACK decoder against loona-hpack's, header
//! block after header block on one decoder each, as on a connection. Two
//! decoders whose dynamic tables drift apart read different fields from the
//! same bytes: a proxy and the server behind it would then disagree on a
//! request's headers.
//!
//! giong-http may refuse what loona-hpack takes (it refuses a table size
//! update after a field, and integers past what a table can index, on
//! purpose); once it refuses, the connection is over and the run stops.
//! What giong-http takes, loona-hpack must take too, with the same fields in
//! the same order. loona-hpack refuses a block that ends in a table size
//! update, which RFC 7541 allows (a block can be only size updates); that
//! refusal comes after every field and every update is applied, so it
//! counts as taken.
#![no_main]

use giong_http::fuzzing::hpack_blocks;
use libfuzzer_sys::fuzz_target;
use loona_hpack::decoder::DecoderError;

/// The table limits tried (what `SETTINGS_HEADER_TABLE_SIZE` would say).
const LIMITS: [usize; 5] = [0, 1, 64, 256, 4096];

fuzz_target!(|data: &[u8]| {
    // Byte 0 picks the limit; then blocks, each after a two-byte length.
    let Some((&pick, mut rest)) = data.split_first() else {
        return;
    };
    let limit = LIMITS[usize::from(pick) % LIMITS.len()];
    let mut blocks = Vec::new();
    while rest.len() >= 2 && blocks.len() < 16 {
        let len = usize::from(u16::from_be_bytes([rest[0], rest[1]])).min(rest.len() - 2);
        blocks.push(&rest[2..2 + len]);
        rest = &rest[2 + len..];
    }

    let ours = hpack_blocks(limit, &blocks);
    let mut theirs = loona_hpack::Decoder::new();
    theirs.set_max_allowed_table_size(limit);
    theirs.set_max_table_size(limit);
    for (i, (block, ours)) in blocks.iter().zip(&ours).enumerate() {
        let Ok(ours) = ours else {
            return;
        };
        let mut fields = Vec::new();
        let result =
            theirs.decode_with_cb(block, |n, v| fields.push((n.into_owned(), v.into_owned())));
        match result {
            Ok(()) | Err(DecoderError::SizeUpdateAtEnd) => {}
            Err(e) => panic!(
                "block {i} (limit {limit}): giong-http took {} fields, loona-hpack refused: {e:?}",
                ours.len()
            ),
        }
        assert_eq!(
            ours, &fields,
            "block {i} (limit {limit}): the decoders read different fields"
        );
    }
});

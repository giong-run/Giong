### Security

- **giong-http**: with a QPACK dynamic table (`Server::qpack_table_size` or
  `ClientBuilder::qpack_table_size`, off by default), an encoder-stream instruction that
  arrives in pieces is decoded only once it is whole. Each piece made the decoder read the
  instruction again from its start, copying and Huffman-decoding its first string each time,
  so a peer that sent a long first string and then the rest a byte at a time held a worker for
  as long as it liked: with a 64 KiB table, about 15 s of CPU for 98 KB sent (1.1 ms now), and
  1 s for 26 KB with a 16 KiB table (0.2 ms now).

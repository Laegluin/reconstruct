# reconstruct

A simple program to reconstruct a file from multiple copies with known damaged areas. As long as
there are undamaged areas in the other files for each damaged area, the file is reconstructed by
combining the undamaged areas into a new file. For example:

```bash
reconstruct vid.m2ts --damaged-file copy1.m2ts 268756992:4096 7842097152:4096 8534353920:4096 --damaged-file copy2.m2ts 10612500480:4096

# alternative version:
reconstruct vid.m2ts --default-damage-len 4096 --damaged-file copy1.m2ts 268756992 7842097152 8534353920 --damaged-file copy2.m2ts 10612500480
```

I mainly use this for ripping Blu-rays/DVDs. My drive is not very good and it is almost impossible
to get a rip without errors, so I simply rip the disc multiple times and use this program to combine the
good parts.

## Building

Requires a [rust toolchain](https://rustup.rs/). Build with cargo by running `cargo build --release`.

## Contributing

If you have any ideas or improvements, simply open an issue or submit a PR.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.

## License

Licensed under either of

- Apache License, Version 2.0
   ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license
   ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

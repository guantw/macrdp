# ironrdp-rdpeudp

Local patch of the published 0.1.2 transport dependency. The server opts into
per-connection delivery feedback and adaptive recovery for reliable RDP-UDP2.
The default client and legacy protocol keep their original controller.

When updating, compare against the published crate and run
`cargo test -p ironrdp-rdpeudp --lib` and `cargo test -p ironrdp-server --lib`.

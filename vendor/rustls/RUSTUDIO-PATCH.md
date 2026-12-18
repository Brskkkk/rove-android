This is rustls 0.23.46, vendored from crates.io with its original licenses.

The RbxTransport patch adds an optional `ClientConfig::rbx_transport_capabilities`
field, defaulting to `None`, plus an optional
`ClientConfig::rbx_transport_server_capabilities` (`RbxServerCapabilitiesSlot`)
sink. When `rbx_transport_capabilities` is set, the ClientHello carries private
TLS extension 0xff00 with the specified u64 encoded little-endian; if the server
returns extension 0xff00 in TLS 1.3 `EncryptedExtensions`, the decoded little-endian
u64 is recorded on `CommonState::rbx_transport_server_capabilities()` and written
into the configured `RbxServerCapabilitiesSlot`. Only rustudio's RbxTransport
clients enable this extension; ordinary HTTPS clients omit it. Certificate
validation and TLS cryptography are unchanged.

Changed upstream files:
- src/lib.rs: re-export `RbxServerCapabilitiesSlot`
- src/client/client_conn.rs: optional configuration fields and `RbxServerCapabilitiesSlot`
- src/client/builder.rs: default None
- src/client/hs.rs: ClientHello construction
- src/client/tls13.rs: EncryptedExtensions 0xff00 capture
- src/common_state.rs: `rbx_transport_server_capabilities()` accessor
- src/msgs/enums.rs: extension identifier
- src/msgs/handshake.rs: ClientExtensions & ServerExtensions codec and owned conversion
- src/msgs/handshake_test.rs: ServerExtensions test fixture field

The mask in rustudio-net is tied to the Studio 0.746 protocol template. Its
wire regression test constructs an actual QUIC ClientHello and checks both
the enabled extension bytes and default omission.

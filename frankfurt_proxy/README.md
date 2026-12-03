# Relay Forwarder

This Rust service exposes a small HTTP endpoint for forwarding prebuilt bundle requests to configured relays. It is an optional infrastructure component; the MEV bot itself runs in Rust.

## Configuration

Set `PROXY_LISTEN` to the desired bind address and provide relay URLs and authentication through the runtime configuration. Keep credentials in a secret manager or local environment variables; never commit them.

The service is experimental and is not a security-reviewed public relay. Restrict network access before deployment.
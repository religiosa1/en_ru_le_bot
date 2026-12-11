# TOKEN and CHAT_ID for `run`, same .env as docker compose
set dotenv-load
set positional-arguments

default:
    @just --list

# Run the bot
run:
    cargo run

# Language of a message from stdin, e.g. echo "Привет" | just detect -v --day en
detect *args:
    cargo run -q -- detect "$@"

test:
    cargo test

lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings

build:
    cargo build --release
    cp target/release/en_ru_le_bot .

"""Build the files a progress page needs to run the real engines in a browser.

    rustup target add wasm32-unknown-unknown
    cargo build --release --target wasm32-unknown-unknown   # in this folder
    python3 build.py <the .wasm it made> <output folder>

Writes engine.js (window.ENGINE, base64 WebAssembly) and examples.js
(window.EXAMPLES and window.PRODUCTS, from the mover's fixtures).
"""
import base64
import json
import pathlib
import sys

FIXTURES = pathlib.Path(__file__).resolve().parents[2] / "studio-mover/tests/fixtures"
EXAMPLES = [
    ("Dates like 4/3/27, order unclear", "10_slash_dates_unresolved"),
    ("Times with no time zone", "11_no_time_zone"),
    ("The same person listed twice", "15_duplicate_members"),
    ("File cut off part-way", "17_truncated_last_line"),
    ("Names with stray commas", "07_unquoted_delimiter"),
    ("A clean export", "01_clean"),
]


def text(path: str) -> str:
    return (FIXTURES / path).read_bytes().decode("utf-8-sig")


def main() -> None:
    wasm, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    out.mkdir(parents=True, exist_ok=True)
    engine = base64.b64encode(wasm.read_bytes()).decode()
    (out / "engine.js").write_text(
        "// The billing engine and the mover, compiled from the Rust code to WebAssembly.\n"
        f'window.ENGINE="{engine}";\n'
    )
    examples = [[name, text(f"{d}/customers.csv")] for name, d in EXAMPLES]
    (out / "examples.js").write_text(
        "window.EXAMPLES=" + json.dumps(examples, ensure_ascii=False, indent=1)
        + ";\nwindow.PRODUCTS=" + json.dumps(text("01_clean/products.json")) + ";\n"
    )


if __name__ == "__main__":
    main()

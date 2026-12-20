"""Refresh (or --check) the static public FastAPI contract, never a DB inventory."""
import argparse
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
TARGET = ROOT / "src" / "openapi.json"
sys.path.insert(0, str(ROOT.parent))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as d:
        os.environ.update(TERMOKONTUR_DB=str(Path(d) / "empty.sqlite3"),
                          TERMOKONTUR_FETCH_FIRMWARE="0", MAX_BOT_TOKEN="")
        from termokontur.app import app
        schema = app.openapi()
        schema["info"]["version"] = "__TERMOKONTUR_BUILD_VERSION__"
        # Only the schema goes into the executable. No database, settings or request data.
        expected = json.dumps(schema, ensure_ascii=False, sort_keys=True, indent=2) + "\n"
    if args.check:
        if TARGET.read_text(encoding="utf-8") != expected:
            raise SystemExit("OpenAPI differs; regenerate with openapi_contract.py")
    else:
        TARGET.write_text(expected, encoding="utf-8")


if __name__ == "__main__":
    main()

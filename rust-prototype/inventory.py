"""Generate migration baseline from the actual Python app on disposable data."""
import json
import os
import tempfile
from pathlib import Path


def inventory():
    with tempfile.TemporaryDirectory(prefix="tk-contract-") as directory:
        os.environ["TERMOKONTUR_DB"] = str(Path(directory) / "baseline.sqlite3")
        os.environ["TERMOKONTUR_SECRET"] = "contract-inventory-only-" + "x" * 32
        os.environ["TERMOKONTUR_ADMIN_PASSWORD"] = "inventory-only-password"
        os.environ["MAX_BOT_TOKEN"] = ""
        from termokontur import db
        from termokontur.app import app

        db.initialize()
        schema = app.openapi()
        with db.connect() as conn:
            objects = [
                dict(row)
                for row in conn.execute(
                    "SELECT type,name,tbl_name,sql FROM sqlite_master "
                    "WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name"
                )
            ]
            foreign_keys = {
                row["name"]: [
                    dict(fk)
                    for fk in conn.execute(
                        "SELECT * FROM pragma_foreign_key_list(?)", (row["name"],)
                    )
                ]
                for row in objects
                if row["type"] == "table"
            }
        return {
            "openapi": schema,
            "sqlite_objects": objects,
            "foreign_keys": foreign_keys,
            "routes": sorted(
                [
                    {"path": route.path, "methods": sorted(route.methods or [])}
                    for route in app.routes
                    if hasattr(route, "methods")
                ],
                key=lambda route: (route["path"], route["methods"]),
            ),
        }


if __name__ == "__main__":
    print(json.dumps(inventory(), ensure_ascii=False, indent=2, sort_keys=True))

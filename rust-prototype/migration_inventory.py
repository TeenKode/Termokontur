"""Compare the Python API inventory with the offline Rust HTTP routes.

Usage::

    python rust-prototype/migration_inventory.py rust-prototype/contract.json

The contract is the JSON printed by ``rust-prototype/inventory.py``.  Rust
routes are read statically from ``src/main.rs`` and ``src/offline_http.rs``;
no Rust build (or Python application import) is required.
"""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path
from typing import Any

HTTP_METHODS = {"GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"}
ROUTE_RE = re.compile(r'\.route\(\s*"([^"]+)"\s*,\s*any\(\s*([A-Za-z_][A-Za-z0-9_:]*)')
FUNCTION_RE = re.compile(
    r"(?:pub\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\s*\([^)]*\)"
)


def normalize_path(path: str) -> str:
    """Make equivalent ``{id}``, ``{device_id}``, ``:id`` placeholders match."""
    path = re.sub(r"//+", "/", path.strip())
    if len(path) > 1:
        path = path.rstrip("/")
    parts = []
    for part in path.split("/"):
        if (part.startswith("{") and "}" in part) or part.startswith(":"):
            parts.append("{}")
        elif part.startswith("<") and part.endswith(">"):
            parts.append("{}")
        else:
            parts.append(part)
    return "/".join(parts) or "/"


def _python_routes(contract: dict[str, Any]) -> dict[str, set[str]]:
    """Read OpenAPI operations, falling back to inventory's route list."""
    paths = contract.get("openapi", {}).get("paths", {})
    result: dict[str, set[str]] = {}
    if isinstance(paths, dict) and paths:
        for path, item in paths.items():
            if not isinstance(item, dict):
                continue
            methods = {str(method).upper() for method in item if str(method).upper() in HTTP_METHODS}
            if methods:
                result.setdefault(normalize_path(str(path)), set()).update(methods)
        return result
    for route in contract.get("routes", []):
        if not isinstance(route, dict) or "path" not in route:
            continue
        result.setdefault(normalize_path(str(route["path"])), set()).update(
            str(method).upper() for method in route.get("methods", []) if str(method).upper() in HTTP_METHODS
        )
    return result


def _body(source: str, start: int) -> str:
    opening = source.find("{", start)
    if opening < 0:
        return ""
    depth = 0
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[opening : index + 1]
    return source[opening:]


def _functions(sources: list[str]) -> dict[str, str]:
    result: dict[str, str] = {}
    for source in sources:
        for match in FUNCTION_RE.finditer(source):
            result[match.group(1)] = _body(source, match.end())
    return result


def _handler_methods(handler: str, functions: dict[str, str], seen: set[str] | None = None) -> set[str]:
    """Infer methods from explicit checks and protected()'s GET contract.

    ``any(handler)`` is deliberately not treated as support for every method.
    A route with no detectable method evidence is reported as unknown instead.
    """
    seen = set() if seen is None else seen
    name = handler.split("::")[-1]
    if name in seen:
        return set()
    seen.add(name)
    body = functions.get(name, "")
    methods: set[str] = set()
    if re.search(r"\bprotected\s*\(", body):
        methods.add("GET")
    for value in re.findall(r"method\s*(?:==|!=)\s*Method::([A-Z]+)", body):
        if value in HTTP_METHODS:
            methods.add(value)
    # Follow only tiny forwarding handlers (sensor_challenge -> identity_request).
    # Do not walk the large protected dispatcher: it calls route handlers while
    # dispatching operations, which would incorrectly lend their methods to GET.
    calls = re.findall(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\(", body)
    for called in calls if len(calls) <= 2 else ():
        if called != name and called in functions:
            methods.update(_handler_methods(called, functions, seen))
    return methods


def rust_routes(root: Path) -> list[dict[str, Any]]:
    source_paths = [root / "src" / "main.rs", root / "src" / "offline_http.rs", root / "src" / "sensor_installer.rs", root / "src" / "firmware_http.rs"]
    sources = [path.read_text(encoding="utf-8") for path in source_paths if path.exists()]
    functions = _functions(sources)
    routes: list[dict[str, Any]] = []
    for source in sources:
        for match in ROUTE_RE.finditer(source):
            handler = match.group(2)
            methods = sorted(_handler_methods(handler, functions))
            routes.append({"path": normalize_path(match.group(1)), "methods": methods, "handler": handler})
    return sorted(routes, key=lambda route: (route["path"], route["handler"]))


def inventory(contract: dict[str, Any], rust_root: Path) -> dict[str, Any]:
    python = _python_routes(contract)
    rust_entries = rust_routes(rust_root)
    rust: dict[str, set[str]] = {}
    rust_handlers: dict[str, list[str]] = {}
    for entry in rust_entries:
        rust.setdefault(entry["path"], set()).update(entry["methods"])
        rust_handlers.setdefault(entry["path"], []).append(entry["handler"])

    path_coverage = {
        "python_path_count": len(python),
        "rust_path_count": len(rust),
        "covered": sorted(set(python) & set(rust)),
        "missing": sorted(set(python) - set(rust)),
        "extra": sorted(set(rust) - set(python)),
    }
    method_coverage = []
    remaining = []
    for path in sorted(python):
        expected, implemented = sorted(python[path]), sorted(rust.get(path, set()))
        missing = sorted(set(expected) - set(implemented))
        method_coverage.append({"path": path, "python": expected, "rust": implemented, "missing": missing})
        if path not in rust:
            remaining.append({"path": path, "methods": expected, "reason": "path not implemented"})
        elif missing:
            remaining.append({"path": path, "methods": missing, "reason": "method not implemented"})
    return {
        "python_routes": [{"path": path, "methods": sorted(methods)} for path, methods in sorted(python.items())],
        "rust_routes": [{"path": path, "methods": sorted(rust[path]), "handlers": rust_handlers[path]} for path in sorted(rust)],
        "path_coverage": path_coverage,
        "method_coverage": method_coverage,
        "remaining_endpoints": remaining,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("contract", type=Path, help="JSON emitted by inventory.py")
    parser.add_argument("--rust-root", type=Path, default=None, help="rust-prototype directory (default: alongside this script)")
    args = parser.parse_args()
    rust_root = args.rust_root or Path(__file__).resolve().parent
    contract = json.loads(args.contract.read_text(encoding="utf-8"))
    print(json.dumps(inventory(contract, rust_root), ensure_ascii=False, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()

"""Compare the implemented health route with the running Python baseline."""
import http.client
import json


HEADERS = (
    "content-type",
    "x-content-type-options",
    "referrer-policy",
    "x-frame-options",
    "content-security-policy",
    "allow",
)


def response(port, method):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        connection.request(method, "/health")
        result = connection.getresponse()
        body = result.read()
        return (
            result.status,
            {name: result.getheader(name) for name in HEADERS},
            json.loads(body) if body else None,
        )
    finally:
        connection.close()


def main():
    for method in ("GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"):
        baseline, prototype = response(8092, method), response(18092, method)
        if baseline != prototype:
            raise AssertionError(f"{method}: Python={baseline!r}, Rust={prototype!r}")
        print(f"{method}: {baseline[0]} matches")


if __name__ == "__main__":
    main()

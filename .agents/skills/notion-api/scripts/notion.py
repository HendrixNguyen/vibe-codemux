#!/usr/bin/env python3
"""Call the versioned Notion REST API using only the Python standard library."""

import argparse
import json
import os
from pathlib import Path
import re
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qsl, urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener
from uuid import UUID


BASE_URL = "https://api.notion.com/v1"
API_VERSION = "2026-03-11"
ID_PATTERN = r"(?:[0-9a-f]{32}|[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})"


class ClientError(Exception):
    """A request or response could not be processed."""


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def notion_id(value):
    if re.fullmatch(ID_PATTERN, value, re.IGNORECASE):
        return str(UUID(value))
    parsed = urlsplit(value)
    host = parsed.hostname or ""
    notion_domains = ("notion.so", "notion.site", "notion.com")
    if parsed.scheme == "https" and any(
        host == domain or host.endswith("." + domain) for domain in notion_domains
    ):
        slug = parsed.path.rstrip("/").rsplit("/", 1)[-1]
        match = re.search(rf"(?:^|-)({ID_PATTERN})$", slug, re.IGNORECASE)
        if match:
            return str(UUID(match[1]))
    raise ClientError("Expected a Notion UUID or a Notion URL ending in one.")


def api_path(value):
    path = urlsplit(value)
    if (
        not value.startswith("/")
        or value.startswith("//")
        or path.scheme
        or path.netloc
        or path.fragment
        or path.path == "/v1"
        or path.path.startswith("/v1/")
        or any(character.isspace() or ord(character) < 32 for character in value)
    ):
        raise ClientError("Use an API path such as /users/me with URL-encoded parameters.")
    return path


def json_body(source):
    if source is None:
        return None
    body = json.load(sys.stdin) if source == "-" else json.loads(
        Path(source).read_text(encoding="utf-8")
    )
    if not isinstance(body, dict):
        raise ClientError("The JSON request body must be an object.")
    return body


class NotionClient:
    def __init__(self, token):
        self.token = token
        self.opener = build_opener(NoRedirect())

    def request(self, method, path, body):
        headers = {
            "Accept": "application/json",
            "Authorization": f"Bearer {self.token}",
            "Notion-Version": API_VERSION,
        }
        data = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body, ensure_ascii=False, allow_nan=False).encode("utf-8")
        request = Request(BASE_URL + path, data=data, headers=headers, method=method)
        for attempt in range(3):
            try:
                with self.opener.open(request, timeout=30) as response:
                    payload = response.read()
                    return json.loads(payload) if payload else None
            except HTTPError as error:
                with error:
                    retry_after = error.headers.get("Retry-After", "")
                    pause = int(retry_after) if re.fullmatch(r"[0-9]{1,9}", retry_after) else 2**attempt
                    if error.code != 429 or attempt == 2 or pause > 60:
                        raise ClientError(self.describe_error(error, pause)) from None
                time.sleep(pause)
            except (URLError, TimeoutError, OSError) as error:
                detail = str(error).replace(self.token, "[redacted]")
                raise ClientError(f"Notion request failed. {detail}") from None

    def describe_error(self, error, pause):
        detail = f"HTTP {error.code}"
        try:
            payload = json.loads(error.read())
        except (ValueError, OSError):
            payload = {}
        if isinstance(payload, dict):
            for field in ("code", "message", "request_id"):
                if payload.get(field):
                    detail += f" | {payload[field]}"
        if error.code == 429:
            detail += f" | Retry-After {pause}s"
        return detail.replace(self.token, "[redacted]")

    def list_all(self, method, path, body):
        query = parse_qsl(path.query, keep_blank_values=True)
        seen = {value for key, value in query if key == "start_cursor"}
        if body and isinstance(body.get("start_cursor"), str):
            seen.add(body["start_cursor"])
        results = []
        incomplete = None
        while True:
            page = self.request(method, path.path + ("?" + urlencode(query) if query else ""), body)
            if (
                not isinstance(page, dict)
                or not isinstance(page.get("results"), list)
                or not isinstance(page.get("has_more"), bool)
            ):
                raise ClientError("The endpoint did not return a Notion cursor list.")
            results.extend(page["results"])
            status = page.get("request_status")
            if isinstance(status, dict) and status.get("type") == "incomplete":
                incomplete = status
            if not page["has_more"]:
                page["results"] = results
                if incomplete is not None:
                    page["request_status"] = incomplete
                return page

            cursor = page.get("next_cursor")
            if not isinstance(cursor, str) or not cursor or cursor in seen:
                raise ClientError("Notion returned a missing or repeated pagination cursor.")
            seen.add(cursor)
            if method == "GET":
                query = [(key, value) for key, value in query if key != "start_cursor"]
                query.append(("start_cursor", cursor))
            else:
                body = {**(body or {}), "start_cursor": cursor}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    identifier = commands.add_parser("id", help="Extract a UUID from a Notion link or ID")
    identifier.add_argument("value")
    request = commands.add_parser("request", help="Send a request to the Notion REST API")
    request.add_argument("method", choices=("GET", "POST", "PATCH", "PUT", "DELETE"))
    request.add_argument("path", help="API path without the host or /v1 prefix")
    request.add_argument("--json", metavar="FILE", help="JSON object from FILE, or - for stdin")
    request.add_argument("--all", action="store_true", help="Follow all list cursors")
    args = parser.parse_args()

    try:
        if args.command == "id":
            print(notion_id(args.value))
            return 0
        path = api_path(args.path)
        if args.method == "GET" and args.json is not None:
            raise ClientError("Supply GET parameters in the path's query string.")
        if args.all and args.method != "GET":
            read_post = path.path == "/search" or re.fullmatch(
                rf"/data_sources/{ID_PATTERN}/query", path.path, re.IGNORECASE
            )
            if args.method != "POST" or not read_post:
                raise ClientError("--all is only available for GET, POST /search and data source queries.")
        body = json_body(args.json)
        token = (os.environ.get("NOTION_TOKEN") or os.environ.get("NOTION_API_KEY") or "").strip()
        if not token:
            raise ClientError("Set NOTION_TOKEN or NOTION_API_KEY in the Codex process environment.")
        client = NotionClient(token)
        result = (
            client.list_all(args.method, path, body)
            if args.all
            else client.request(args.method, args.path, body)
        )
        print(json.dumps(result, ensure_ascii=False, indent=2))
        return 0
    except BrokenPipeError:
        return 1
    except (ClientError, ValueError, OSError) as error:
        print(f"notion: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())

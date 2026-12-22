#!/usr/bin/env python3
"""PonyLLM Gateway Ops Skill CLI.

Supports:
- Browser-confirmed authorization link flow (`auth`) with least-privilege scopes
- Aggregate model group management (`aggregate list|add|reorder|remove`)
- Provider management (`provider list|add`)
- Model management (`model list|add`)

Zero third-party dependencies (Python 3 stdlib only). Never prints raw API keys.
"""

from __future__ import annotations

import argparse
import json
import os
import stat
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

DEFAULT_GW = "http://127.0.0.1:8080"
DEFAULT_SCOPES = "aggregate_models:write,providers:write,models:write"
DEFAULT_TOKEN_FILE = Path.home() / ".config" / "ponyllm" / "skill-token.json"
DEFAULT_TTL_SECS = 7 * 24 * 3600
VALID_TIERS = {"F", "S", "L"}


class CliError(Exception):
    def __init__(self, message: str, exit_code: int = 1, details: Any = None):
        super().__init__(message)
        self.exit_code = exit_code
        self.details = details


def normalize_gw(gw: str) -> str:
    return gw.strip().rstrip("/")


def mask_key(key: str) -> str:
    if len(key) <= 12:
        return "***"
    return f"{key[:10]}...{key[-4:]}"


def validate_target(target: str) -> str:
    t = target.strip()
    if "/" not in t:
        raise CliError(f"target '{target}' must be in 'provider/model' format", exit_code=2)
    prov, model = t.split("/", 1)
    if not prov.strip() or not model.strip():
        raise CliError(f"target '{target}' must be in 'provider/model' format", exit_code=2)
    return t


def load_token(args: argparse.Namespace) -> str:
    if getattr(args, "token", None):
        return args.token.strip()
    env_tok = os.environ.get("PONYLLM_SKILL_TOKEN") or os.environ.get("PONYLLM_API_KEY")
    if env_tok and env_tok.strip():
        return env_tok.strip()
    token_file = Path(getattr(args, "token_file", None) or os.environ.get("PONYLLM_SKILL_TOKEN_FILE") or DEFAULT_TOKEN_FILE)
    if token_file.is_file():
        try:
            data = json.loads(token_file.read_text(encoding="utf-8"))
            tok = data.get("api_key", "")
            if isinstance(tok, str) and tok.strip():
                return tok.strip()
        except Exception as exc:
            raise CliError(f"failed to read token file {token_file}: {exc}", exit_code=2)
    raise CliError(
        f"no gateway token found; run `auth --gw <url>` first or pass --token / PONYLLM_SKILL_TOKEN",
        exit_code=2,
    )


def save_token_file(token_file: Path, payload: dict[str, Any]) -> None:
    token_file.parent.mkdir(parents=True, exist_ok=True)
    tmp = token_file.with_suffix(token_file.suffix + ".tmp")
    fd = os.open(str(tmp), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(payload, f, indent=2, ensure_ascii=False)
            f.write("\n")
    except Exception:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    os.chmod(tmp, stat.S_IRUSR | stat.S_IWUSR)
    os.replace(tmp, token_file)


def http_json(
    method: str,
    url: str,
    *,
    token: str | None = None,
    body: dict[str, Any] | None = None,
    if_match: str | None = None,
    timeout: float = 30.0,
) -> tuple[int, Any]:
    headers = {"Accept": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if if_match is not None:
        headers["If-Match"] = str(if_match)
    data_bytes = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data_bytes = json.dumps(body).encode("utf-8")

    req = urllib.request.Request(url, data=data_bytes, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            parsed = json.loads(raw) if raw.strip() else {}
            return resp.status, parsed
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw) if raw.strip() else {}
        except Exception:
            parsed = {"raw": raw}
        return err.code, parsed
    except urllib.error.URLError as err:
        raise CliError(f"network error calling {method} {url}: {err.reason}", exit_code=1)


def require_ok(status: int, data: Any, context: str) -> Any:
    if 200 <= status < 300:
        return data
    err_obj = data.get("error") if isinstance(data, dict) else None
    msg = err_obj.get("message") if isinstance(err_obj, dict) else str(data)
    code = err_obj.get("code") if isinstance(err_obj, dict) else None
    suffix = f" ({code})" if code else ""
    raise CliError(f"{context} failed [HTTP {status}{suffix}]: {msg}", exit_code=1, details=data)


def fetch_config_version(gw: str, token: str) -> int:
    status, data = http_json("GET", f"{gw}/api/admin/overview", token=token)
    body = require_ok(status, data, "GET /api/admin/overview")
    ver = body.get("config_version")
    if not isinstance(ver, int):
        raise CliError("overview response missing integer config_version", exit_code=1)
    return ver


def cmd_auth(args: argparse.Namespace) -> dict[str, Any]:
    token_file = Path(args.token_file or os.environ.get("PONYLLM_SKILL_TOKEN_FILE") or DEFAULT_TOKEN_FILE)
    pending_file = token_file.with_suffix(token_file.suffix + ".pending")

    if getattr(args, "resume", False):
        if not pending_file.is_file():
            raise CliError(f"no pending auth session file found at {pending_file}", exit_code=2)
        pending_data = json.loads(pending_file.read_text(encoding="utf-8"))
        gw = normalize_gw(pending_data["gateway"])
        session_id = pending_data["session_id"]
        poll_secret = pending_data["poll_secret"]
        auth_url = pending_data.get("auth_url", "")
        started = pending_data
        scopes = []
    else:
        gw = normalize_gw(args.gw)
        scopes = [s.strip() for s in args.scopes.split(",") if s.strip()]
        if not scopes:
            raise CliError("at least one scope must be specified", exit_code=2)

        status, data = http_json(
            "POST",
            f"{gw}/api/skill-auth/sessions",
            body={
                "skill_name": args.skill_name,
                "scopes": scopes,
                "ttl_secs": args.ttl,
            },
        )
        started = require_ok(status, data, "POST /api/skill-auth/sessions")
        session_id = started["session_id"]
        poll_secret = started["poll_secret"]
        auth_url = f"{gw}{started['auth_path']}"

    if args.no_wait:
        save_token_file(
            pending_file,
            {
                "gateway": gw,
                "session_id": session_id,
                "poll_secret": poll_secret,
                "auth_url": auth_url,
                "expires_at": started.get("expires_at"),
            },
        )
        return {
            "status": "pending",
            "session_id": session_id,
            "auth_url": auth_url,
            "scopes": started.get("scopes", scopes),
            "expires_at": started.get("expires_at"),
            "pending_file": str(pending_file),
        }

    if not args.json:
        print(f"请在浏览器打开以下授权链接并确认权限：\n  {auth_url}\n", file=sys.stderr)
        print("等待管理员审批中...", file=sys.stderr, flush=True)

    deadline = time.monotonic() + float(args.timeout)

    while time.monotonic() < deadline:
        p_status, p_data = http_json(
            "POST",
            f"{gw}/api/skill-auth/sessions/{urllib.parse.quote(session_id, safe='')}/poll",
            body={"poll_secret": poll_secret},
        )
        if p_status == 410:
            raise CliError("authorization session expired or already claimed", exit_code=1, details=p_data)
        polled = require_ok(p_status, p_data, "POST /api/skill-auth/sessions/{id}/poll")
        st = polled.get("status")
        if st == "pending":
            time.sleep(max(0.2, float(args.poll_interval)))
            continue
        if st == "denied":
            raise CliError("authorization request was denied by admin", exit_code=1)
        if st == "approved":
            api_key = polled.get("api_key", "")
            if not api_key:
                raise CliError("approved response missing api_key", exit_code=1)
            save_token_file(
                token_file,
                {
                    "gateway": gw,
                    "key_id": polled.get("key_id"),
                    "api_key": api_key,
                    "scopes": polled.get("scopes", []),
                    "expires_at": polled.get("expires_at"),
                },
            )
            return {
                "status": "approved",
                "gateway": gw,
                "key_id": polled.get("key_id"),
                "masked_key": mask_key(api_key),
                "scopes": polled.get("scopes", []),
                "expires_at": polled.get("expires_at"),
                "token_file": str(token_file),
            }
        raise CliError(f"unexpected poll status: {st}", exit_code=1)

    raise CliError("timed out waiting for authorization approval", exit_code=1)


def fetch_aggregates(gw: str, token: str) -> tuple[list[dict[str, Any]], int]:
    status, data = http_json("GET", f"{gw}/api/admin/aggregate-models", token=token)
    body = require_ok(status, data, "GET /api/admin/aggregate-models")
    return list(body.get("aggregate_models", [])), int(body.get("config_version", 0))


def put_aggregates(
    gw: str, token: str, models: list[dict[str, Any]], config_version: int, dry_run: bool
) -> dict[str, Any]:
    payload = {"aggregate_models": models}
    if dry_run:
        return {
            "dry_run": True,
            "config_version": config_version,
            "aggregate_models": models,
        }
    status, data = http_json(
        "PUT",
        f"{gw}/api/admin/aggregate-models",
        token=token,
        body=payload,
        if_match=str(config_version),
    )
    return require_ok(status, data, "PUT /api/admin/aggregate-models")


def find_group_index(models: list[dict[str, Any]], group_name: str) -> int | None:
    for idx, item in enumerate(models):
        if item.get("name") == group_name:
            return idx
    return None


def cmd_aggregate_list(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    models, ver = fetch_aggregates(gw, token)
    return {"config_version": ver, "aggregate_models": models}


def cmd_aggregate_add(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    target = validate_target(args.target)
    group_name = args.group.strip()
    if not group_name:
        raise CliError("--group must not be empty", exit_code=2)

    models, ver = fetch_aggregates(gw, token)
    idx = find_group_index(models, group_name)
    if idx is None:
        if not args.create:
            raise CliError(
                f"aggregate group '{group_name}' not found (pass --create to create it)",
                exit_code=1,
            )
        models.append(
            {
                "name": group_name,
                "chain": [target],
                "cooldown_secs": max(1, int(args.cooldown) if args.cooldown is not None else 90),
            }
        )
    else:
        chain: list[str] = list(models[idx].get("chain", []))
        if target in chain:
            chain.remove(target)
        if args.position is not None:
            if int(args.position) < 0:
                raise CliError("--position must be >= 0", exit_code=2)
            pos = min(int(args.position), len(chain))
            chain.insert(pos, target)
        else:
            chain.append(target)
        models[idx]["chain"] = chain
        if args.cooldown is not None:
            models[idx]["cooldown_secs"] = max(1, int(args.cooldown))

    return put_aggregates(gw, token, models, ver, args.dry_run)


def cmd_aggregate_reorder(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    group_name = args.group.strip()
    models, ver = fetch_aggregates(gw, token)
    idx = find_group_index(models, group_name)
    if idx is None:
        raise CliError(f"aggregate group '{group_name}' not found", exit_code=1)

    chain: list[str] = list(models[idx].get("chain", []))
    if args.order:
        desired = [validate_target(x) for x in args.order.split(",") if x.strip()]
        if sorted(desired) != sorted(chain) or len(desired) != len(chain):
            raise CliError(
                f"--order must be an exact permutation of existing chain {chain}",
                exit_code=2,
            )
        models[idx]["chain"] = desired
    elif args.target is not None and args.position is not None:
        target = validate_target(args.target)
        if target not in chain:
            raise CliError(f"target '{target}' is not in aggregate group '{group_name}'", exit_code=1)
        if int(args.position) < 0:
            raise CliError("--position must be >= 0", exit_code=2)
        chain.remove(target)
        pos = min(int(args.position), len(chain))
        chain.insert(pos, target)
        models[idx]["chain"] = chain
    else:
        raise CliError("provide either --order or both --target and --position", exit_code=2)

    return put_aggregates(gw, token, models, ver, args.dry_run)


def cmd_aggregate_remove(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    group_name = args.group.strip()
    target = validate_target(args.target)
    models, ver = fetch_aggregates(gw, token)
    idx = find_group_index(models, group_name)
    if idx is None:
        raise CliError(f"aggregate group '{group_name}' not found", exit_code=1)

    chain: list[str] = list(models[idx].get("chain", []))
    if target not in chain:
        raise CliError(f"target '{target}' not found in aggregate group '{group_name}'", exit_code=1)

    chain = [c for c in chain if c != target]
    if not chain:
        if not args.delete_empty_group:
            raise CliError(
                f"removing '{target}' would leave aggregate group '{group_name}' empty; "
                "pass --delete-empty-group to remove the entire group",
                exit_code=2,
            )
        models.pop(idx)
    else:
        models[idx]["chain"] = chain

    return put_aggregates(gw, token, models, ver, args.dry_run)


def cmd_provider_list(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    status, data = http_json("GET", f"{gw}/api/admin/providers", token=token)
    providers = require_ok(status, data, "GET /api/admin/providers")
    return {"providers": providers}


def cmd_provider_add(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    name = args.name.strip()
    base_url = args.base_url.strip()
    if not name or not base_url:
        raise CliError("--name and --base-url are required", exit_code=2)

    payload: dict[str, Any] = {
        "name": name,
        "base_url": base_url,
        "default_model": args.default_model.strip(),
        "strategy": args.strategy,
        "billing_mode": args.billing_mode,
        "input_price": args.input_price,
        "cached_price": args.cached_price,
        "output_price": args.output_price,
    }
    if args.protocol:
        payload["default_protocol"] = args.protocol
    if args.proxy:
        payload["proxy"] = args.proxy

    ver = fetch_config_version(gw, token)
    if args.dry_run:
        return {"dry_run": True, "config_version": ver, "payload": payload}

    status, data = http_json(
        "POST",
        f"{gw}/api/admin/providers",
        token=token,
        body=payload,
        if_match=str(ver),
    )
    return require_ok(status, data, "POST /api/admin/providers")


def cmd_model_list(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    if args.provider:
        url = f"{gw}/api/admin/providers/{urllib.parse.quote(args.provider.strip(), safe='')}/models"
    else:
        url = f"{gw}/api/admin/models"
    status, data = http_json("GET", url, token=token)
    models = require_ok(status, data, f"GET {url}")
    return {"models": models}


def cmd_model_add(args: argparse.Namespace) -> dict[str, Any]:
    gw = normalize_gw(args.gw)
    token = load_token(args)
    provider = args.provider.strip()
    name = args.name.strip()
    if not provider or not name:
        raise CliError("--provider and --name are required", exit_code=2)
    tier = args.tier.strip().upper()
    if tier not in VALID_TIERS:
        raise CliError(f"--tier must be one of {sorted(VALID_TIERS)}", exit_code=2)

    payload: dict[str, Any] = {
        "provider": provider,
        "name": name,
        "tier": tier,
        "protocol": args.protocol,
        "pricing_mode": args.pricing_mode.lower(),
    }
    if args.context_window:
        payload["context_window"] = args.context_window
    if args.max_output:
        payload["max_output"] = args.max_output
    if args.input_types:
        payload["input_types"] = [x.strip() for x in args.input_types.split(",") if x.strip()]
    if args.output_types:
        payload["output_types"] = [x.strip() for x in args.output_types.split(",") if x.strip()]
    if args.thinking_default:
        payload["thinking_default"] = args.thinking_default
    if args.thinking_max:
        payload["thinking_max"] = args.thinking_max

    ver = fetch_config_version(gw, token)
    if args.dry_run:
        return {"dry_run": True, "config_version": ver, "payload": payload}

    status, data = http_json(
        "POST",
        f"{gw}/api/admin/models",
        token=token,
        body=payload,
        if_match=str(ver),
    )
    return require_ok(status, data, "POST /api/admin/models")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="gateway_ops.py",
        description="PonyLLM Gateway Ops Skill CLI (auth link, aggregate models, providers, models)",
    )
    parser.add_argument("--gw", default=os.environ.get("PONYLLM_GW", DEFAULT_GW), help="Gateway base URL")
    parser.add_argument("--token", default=None, help="Explicit bearer token (overrides token file)")
    parser.add_argument("--token-file", default=None, help="Path to saved skill token JSON file")
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON on stdout")

    sub = parser.add_subparsers(dest="command", required=True)

    # auth
    p_auth = sub.add_parser("auth", help="Start browser authorization link flow and save scoped token")
    p_auth.add_argument("--skill-name", default="ponyllm-gateway-ops")
    p_auth.add_argument("--scopes", default=DEFAULT_SCOPES, help="Comma-separated skill scopes")
    p_auth.add_argument("--ttl", type=int, default=DEFAULT_TTL_SECS, help="Requested token TTL in seconds")
    p_auth.add_argument("--poll-interval", type=float, default=2.0)
    p_auth.add_argument("--timeout", type=float, default=600.0)
    p_auth.add_argument("--no-wait", action="store_true", help="Save pending session and print auth_url without polling")
    p_auth.add_argument("--resume", action="store_true", help="Resume polling a previously saved --no-wait session")
    p_auth.set_defaults(func=cmd_auth)

    # aggregate
    p_agg = sub.add_parser("aggregate", help="Manage aggregate model groups")
    agg_sub = p_agg.add_subparsers(dest="subcommand", required=True)

    p_agg_list = agg_sub.add_parser("list", help="List aggregate model groups")
    p_agg_list.set_defaults(func=cmd_aggregate_list)

    p_agg_add = agg_sub.add_parser("add", help="Add a provider/model entry to an aggregate group")
    p_agg_add.add_argument("--group", required=True, help="Aggregate group name")
    p_agg_add.add_argument("--target", required=True, help="Target model in 'provider/model' format")
    p_agg_add.add_argument("--position", type=int, default=None, help="0-based insertion index")
    p_agg_add.add_argument("--cooldown", type=int, default=None, help="Cooldown seconds (default 90 when creating)")
    p_agg_add.add_argument("--create", action="store_true", help="Create group if it does not exist")
    p_agg_add.add_argument("--dry-run", action="store_true")
    p_agg_add.set_defaults(func=cmd_aggregate_add)

    p_agg_reorder = agg_sub.add_parser("reorder", help="Reorder models in an aggregate group")
    p_agg_reorder.add_argument("--group", required=True)
    p_agg_reorder.add_argument("--order", default=None, help="Full comma-separated ordered chain")
    p_agg_reorder.add_argument("--target", default=None, help="Single target to move")
    p_agg_reorder.add_argument("--position", type=int, default=None, help="New 0-based index for --target")
    p_agg_reorder.add_argument("--dry-run", action="store_true")
    p_agg_reorder.set_defaults(func=cmd_aggregate_reorder)

    p_agg_rm = agg_sub.add_parser("remove", help="Remove a provider/model entry from an aggregate group")
    p_agg_rm.add_argument("--group", required=True)
    p_agg_rm.add_argument("--target", required=True)
    p_agg_rm.add_argument("--delete-empty-group", action="store_true")
    p_agg_rm.add_argument("--dry-run", action="store_true")
    p_agg_rm.set_defaults(func=cmd_aggregate_remove)

    # provider
    p_prov = sub.add_parser("provider", help="Manage gateway providers")
    prov_sub = p_prov.add_subparsers(dest="subcommand", required=True)

    p_prov_list = prov_sub.add_parser("list", help="List configured providers")
    p_prov_list.set_defaults(func=cmd_provider_list)

    p_prov_add = prov_sub.add_parser("add", help="Add a new provider to the gateway")
    p_prov_add.add_argument("--name", required=True)
    p_prov_add.add_argument("--base-url", required=True)
    p_prov_add.add_argument("--default-model", default="default")
    p_prov_add.add_argument("--protocol", default="chat")
    p_prov_add.add_argument("--strategy", default="priority", choices=["priority", "round_robin", "weighted"])
    p_prov_add.add_argument("--billing-mode", default="metered", choices=["metered", "plan", "free"])
    p_prov_add.add_argument("--proxy", default=None)
    p_prov_add.add_argument("--input-price", type=float, default=0.0)
    p_prov_add.add_argument("--cached-price", type=float, default=0.0)
    p_prov_add.add_argument("--output-price", type=float, default=0.0)
    p_prov_add.add_argument("--dry-run", action="store_true")
    p_prov_add.set_defaults(func=cmd_provider_add)

    # model
    p_mod = sub.add_parser("model", help="Manage gateway models")
    mod_sub = p_mod.add_subparsers(dest="subcommand", required=True)

    p_mod_list = mod_sub.add_parser("list", help="List configured models")
    p_mod_list.add_argument("--provider", default=None)
    p_mod_list.set_defaults(func=cmd_model_list)

    p_mod_add = mod_sub.add_parser("add", help="Add a new model to an existing provider")
    p_mod_add.add_argument("--provider", required=True)
    p_mod_add.add_argument("--name", required=True)
    p_mod_add.add_argument("--tier", default="S")
    p_mod_add.add_argument("--context-window", default=None)
    p_mod_add.add_argument("--max-output", default=None)
    p_mod_add.add_argument("--protocol", default="chat")
    p_mod_add.add_argument("--input-types", default=None)
    p_mod_add.add_argument("--output-types", default=None)
    p_mod_add.add_argument("--thinking-default", default=None)
    p_mod_add.add_argument("--thinking-max", default=None)
    p_mod_add.add_argument("--pricing-mode", default="uniform")
    p_mod_add.add_argument("--dry-run", action="store_true")
    p_mod_add.set_defaults(func=cmd_model_add)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        result = args.func(args)
    except CliError as err:
        print(f"error: {err}", file=sys.stderr)
        return err.exit_code
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr)
        return 130

    if args.json:
        print(json.dumps(result, ensure_ascii=False))
    else:
        print(json.dumps(result, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

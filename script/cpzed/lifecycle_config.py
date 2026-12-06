#!/usr/bin/env python3
"""CPZed lifecycle config loader (LC). Stdlib only.

Reads ~/.config/cpzed/lifecycle.json, validates it against
lifecycle.schema.json (next to this file) and returns the effective values
with the source of each key.  Design: designs/thread-lifecycle.md section 11.

Precedence: defaults < file < machines.<this host> < OFF file.
A bad value is dropped from its layer (that key keeps the value of the layer
below, i.e. the default when no lower layer sets it) and an error is listed.
Unknown keys are warnings.  An unparsable file or an unknown `version` sets
`do_nothing`: the supervisor must take no destructive action.

    lifecycle_config.py --status [--json] [--home DIR] [--hostname NAME]
"""
import copy
import json
import os
import socket
import sys

SCHEMA_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "lifecycle.schema.json")
CONFIG_REL = os.path.join(".config", "cpzed", "lifecycle.json")
EFFECTIVE_REL = os.path.join(".config", "cpzed", "lifecycle.effective.json")
OFF_REL = os.path.join(".claude", "cpzed-lifecycle", "OFF")
SUPPORTED_VERSION = 1


def load_schema(path=SCHEMA_PATH):
    with open(path) as f:
        return json.load(f)


def schema_defaults(node):
    """Default value of a schema node (objects: the tree of their children)."""
    if "properties" in node:
        return {k: schema_defaults(v) for k, v in node["properties"].items()}
    return copy.deepcopy(node.get("default"))


def _is_int(v):
    return isinstance(v, int) and not isinstance(v, bool)


def _is_version_one(v):
    """Strictly the integer 1 (not 1.0, not True): the Rust loader agrees."""
    return _is_int(v) and v == SUPPORTED_VERSION


def deep_merge(base, over):
    """Merge `over` into `base`: dicts recursively, everything else replaced."""
    if isinstance(base, dict) and isinstance(over, dict):
        for k, v in over.items():
            base[k] = deep_merge(base[k], v) if k in base else copy.deepcopy(v)
        return base
    return copy.deepcopy(over)


def check_value(node, value, path):
    """Return an error string for `value` against a leaf/array/map node, or None."""
    t = node.get("type")
    if t == "boolean":
        return None if isinstance(value, bool) else f"{path}: expected boolean, got {value!r}"
    if t == "integer":
        if not _is_int(value):
            return f"{path}: expected integer, got {value!r}"
        if "minimum" in node and value < node["minimum"]:
            return f"{path}: {value} is below the minimum {node['minimum']}"
        if "maximum" in node and value > node["maximum"]:
            return f"{path}: {value} is above the maximum {node['maximum']}"
        if "enum" in node and value not in node["enum"]:
            return f"{path}: {value!r} is not one of {node['enum']}"
        return None
    if t == "string":
        if not isinstance(value, str):
            return f"{path}: expected string, got {value!r}"
        if value in node.get("x-not-implemented", []):
            return f"{path}: {value!r} is not implemented"
        if "enum" in node and value not in node["enum"]:
            return f"{path}: {value!r} is not one of {node['enum']}"
        return None
    if t == "array":
        if not isinstance(value, list):
            return f"{path}: expected array, got {value!r}"
        if len(value) < node.get("minItems", 0):
            return f"{path}: needs at least {node['minItems']} item(s)"
        for n, item in enumerate(value):
            err = check_value(node.get("items", {}), item, f"{path}[{n}]")
            if err:
                return err
        return None
    if t == "object":
        if not isinstance(value, dict):
            return f"{path}: expected object, got {value!r}"
        sub = node.get("additionalProperties")
        if sub:
            for k, v in value.items():
                err = check_value(sub, v, f"{path}.{k}")
                if err:
                    return err
        return None
    return None


def validate_layer(node, data, path, errors, warnings, skip=()):
    """Keep only the valid keys of `data` (a layer); list errors/warnings."""
    out = {}
    if not isinstance(data, dict):
        errors.append(f"{path or '<root>'}: expected object, got {data!r}")
        return out
    props = node.get("properties", {})
    for key, value in data.items():
        full = f"{path}.{key}" if path else key
        if key in skip:
            continue
        if key not in props:
            warnings.append(f"{full}: unknown key ignored")
            continue
        child = props[key]
        if "properties" in child:
            sub = validate_layer(child, value, full, errors, warnings)
            if sub:
                out[key] = sub
        else:
            err = check_value(child, value, full)
            if err:
                errors.append(err)
            else:
                out[key] = value
    return out


def _overlay(base, base_src, layer, source, prefix=""):
    """Apply `layer` over `base` in place, recording sources by dotted key."""
    for key, value in layer.items():
        full = f"{prefix}.{key}" if prefix else key
        if isinstance(value, dict) and isinstance(base.get(key), dict) and full not in ("hosts",):
            _overlay(base[key], base_src, value, source, full)
        else:
            base[key] = copy.deepcopy(value)
            base_src[full] = source
            if isinstance(value, dict):
                for k in [k for k in base_src if k.startswith(full + ".")]:
                    del base_src[k]


def _leaves(tree, prefix=""):
    for k, v in tree.items():
        full = f"{prefix}.{k}" if prefix else k
        if isinstance(v, dict) and full not in ("hosts", "machines"):
            yield from _leaves(v, full)
        else:
            yield full


def _norm_host(name):
    name = (name or "").strip().lower()
    return name[:-6] if name.endswith(".local") else name


def match_host(hosts, hostname):
    """The key of `hosts` whose value equals `hostname` (case-insensitive,
    `.local` optional), or None."""
    want = _norm_host(hostname)
    if not want:
        return None
    for name, value in hosts.items():
        if isinstance(value, str) and _norm_host(value) == want:
            return name
    return None


def load(home, hostname=None, schema=None):
    """Effective config for `home` (a directory; tests pass a temp dir).

    Returns {effective, sources, errors, warnings, do_nothing, host, off,
    config_path}.  Missing file = defaults.
    """
    schema = schema or load_schema()
    hostname = socket.gethostname() if hostname is None else hostname
    path = os.path.join(home, CONFIG_REL)
    result = {"errors": [], "warnings": [], "do_nothing": False, "host": None,
              "off": False, "config_path": path}
    effective = schema_defaults(schema)
    sources = {k: "default" for k in _leaves(effective)}
    errors, warnings = result["errors"], result["warnings"]

    raw = None
    try:
        with open(path, "rb") as f:
            raw = f.read()
    except FileNotFoundError:
        pass
    except OSError as e:
        errors.append(f"{path}: unreadable ({e}); doing nothing")
        result["do_nothing"] = True
    file_layer, machines, hosts_from_file = {}, effective["machines"], None
    if raw is not None:
        try:
            doc = json.loads(raw.decode("utf-8"))
            if not isinstance(doc, dict):
                raise ValueError("top level is not an object")
        except (ValueError, UnicodeDecodeError) as e:
            errors.append(f"{path}: unparsable ({e}); doing nothing")
            result["do_nothing"] = True
            doc = None
        if doc is not None and not _is_version_one(doc.get("version", SUPPORTED_VERSION)):
            errors.append(f"{path}: unknown version {doc.get('version')!r} (supported: {SUPPORTED_VERSION}); doing nothing")
            result["do_nothing"] = True
            doc = None
        if doc is not None:
            file_layer = validate_layer(schema, doc, "", errors, warnings, skip=("machines",))
            # `hosts` and `machines` MERGE over the defaults.
            if "hosts" in file_layer:
                hosts_from_file = deep_merge(effective["hosts"], file_layer.pop("hosts"))
            if "machines" in doc:
                err = check_value(schema["properties"]["machines"], doc["machines"], "machines")
                if err:
                    errors.append(err)
                else:
                    machines = deep_merge(machines, doc["machines"])
                    sources["machines"] = "file"
    if result["do_nothing"]:
        effective = schema_defaults(schema)
        sources = {k: "default" for k in _leaves(effective)}
        machines = effective["machines"]
    else:
        _overlay(effective, sources, file_layer, "file")
        effective["machines"] = machines
        if hosts_from_file is not None:
            effective["hosts"] = hosts_from_file
            sources["hosts"] = "file"
        host = match_host(effective["hosts"], hostname)
        result["host"] = host
        if host and isinstance(machines.get(host), dict):
            layer = validate_layer(schema, machines[host], f"machines.{host}", errors, warnings, skip=("machines", "version"))
            _overlay(effective, sources, layer, "machine")
    if os.path.exists(os.path.join(home, OFF_REL)):
        result["off"] = True
        effective["enabled"] = False
        sources["enabled"] = "OFF"
    result["effective"] = effective
    result["sources"] = sources
    return result


def format_status(res):
    lines = [f"config: {res['config_path']}", f"host: {res['host'] or '(no match)'}"]
    if res["do_nothing"]:
        lines.append("STATE: do nothing (config unusable)")
    if res["off"]:
        lines.append("STATE: OFF file present (enabled forced to false)")
    flat = {}

    def walk(tree, prefix=""):
        for k, v in tree.items():
            full = f"{prefix}.{k}" if prefix else k
            if isinstance(v, dict) and full not in ("hosts", "machines"):
                walk(v, full)
            else:
                flat[full] = v
    walk(res["effective"])
    for key, value in flat.items():
        lines.append(f"  {key} = {json.dumps(value)}  [{res['sources'].get(key, 'default')}]")
    lines += [f"error: {e}" for e in res["errors"]] + [f"warning: {w}" for w in res["warnings"]]
    return "\n".join(lines)


def main(argv):
    args = list(argv)
    as_json = "--json" in args
    home = os.path.expanduser("~")
    hostname = None
    for flag in ("--home", "--hostname"):
        if flag in args:
            n = args.index(flag)
            value = args[n + 1]
            if flag == "--home":
                home = value
            else:
                hostname = value
    if "--status" not in args:
        print(__doc__)
        return 2
    res = load(home, hostname)
    print(json.dumps(res, indent=2, sort_keys=True) if as_json else format_status(res))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env python3
"""Create and verify derived local Ollama tags from Modelfiles."""

from __future__ import annotations

import argparse
import math
import re
import shlex
import shutil
import subprocess
import sys
from dataclasses import dataclass, field
from decimal import Decimal, InvalidOperation
from pathlib import Path

DEFAULT_TAGS = (
    "inkling-2-mini:32k-cg",
    "qwen3.8:27b-ud-q5-k-xl-cg",
)
INT_PARAMS = {"num_ctx", "top_k", "draft_num_predict"}
FLOAT_PARAMS = {
    "temperature", "top_p", "min_p", "presence_penalty", "repeat_penalty",
}
NAME_PART = r"[A-Za-z0-9_][A-Za-z0-9_.-]*"
MODEL_RE = re.compile(rf"{NAME_PART}(?:/{NAME_PART}){{0,2}}(?::{NAME_PART})?")


class TagError(Exception):
    """An input, command, or verification failure."""


@dataclass
class Recipe:
    path: Path
    tag: str = ""
    base: str = ""
    params: list[tuple[str, str]] = field(default_factory=list)
    expected_base_id: str = ""


@dataclass
class Installed:
    name: str
    id: str
    remote: bool


def say(message: str = "") -> None:
    print(message, flush=True)


def error(message: str) -> None:
    sys.stdout.flush()
    print(message, file=sys.stderr, flush=True)


def split_name(name: str) -> tuple[str, str]:
    slash = name.rfind("/")
    colon = name.rfind(":")
    if colon > slash:
        return name[:colon], name[colon + 1:]
    return name, "latest"


def canonical(name: str) -> str:
    model, tag = split_name(name)
    parts = model.split("/")
    if len(parts) == 1:
        parts = ["registry.ollama.ai", "library", parts[0]]
    elif len(parts) == 2:
        parts = ["registry.ollama.ai", *parts]
    return "/".join(parts + [tag]).lower()


def validate_name(name: str, path: Path) -> None:
    if not MODEL_RE.fullmatch(name):
        raise TagError(f"{path.name}: expected a local Ollama model name, got {name!r}")
    model, tag = split_name(name)
    first = model.split("/")[0]
    if model.count("/") == 2 and "." not in first and ":" not in first and first != "localhost":
        raise TagError(f"{path.name}: invalid registry name {name!r}")
    if tag.lower() == "cloud" or tag.lower().endswith("-cloud"):
        raise TagError(f"{path.name}: cloud models are not supported: {name}")


def numeric_equal(a: str, b: str) -> bool:
    try:
        x, y = Decimal(a), Decimal(b)
        return x.is_finite() and y.is_finite() and x == y
    except InvalidOperation:
        return False


def parse_recipe(path: Path) -> Recipe:
    recipe = Recipe(path=path.resolve())
    tags: list[str] = []
    bases: list[str] = []
    seen: set[str] = set()
    for number, raw in enumerate(path.read_text(encoding="utf-8-sig").splitlines(), 1):
        line = raw.strip()
        where = f"{path.name}:{number}"
        if not line:
            continue
        if line.startswith("#"):
            match = re.fullmatch(r"#\s*Bakeoff tag:\s*(\S+)\s*", line)
            if match:
                tags.append(match.group(1))
            match = re.fullmatch(r"#\s*Expected base ID from the #1577 study:\s*([0-9a-f]{12})\.\s*", line)
            if match:
                recipe.expected_base_id = match.group(1)
            continue
        parts = line.split(None, 1)
        directive = parts[0].upper()
        if len(parts) != 2:
            raise TagError(f"{where}: missing value for {directive}")
        value = parts[1].strip()
        if directive == "FROM":
            validate_name(value, path)
            bases.append(value)
        elif directive == "PARAMETER":
            kv = value.split(None, 1)
            if len(kv) != 2:
                raise TagError(f"{where}: PARAMETER needs a name and value")
            key, val = kv[0], kv[1].strip()
            if key == "stop":
                recipe.params.append((key, val))
                continue
            if key not in INT_PARAMS | FLOAT_PARAMS:
                raise TagError(
                    f"{where}: unsupported PARAMETER {key!r}; thinking is controlled per request"
                )
            if key in seen:
                raise TagError(f"{where}: duplicate PARAMETER {key}")
            seen.add(key)
            try:
                if key in INT_PARAMS:
                    if not re.fullmatch(r"-?\d+", val):
                        raise ValueError(val)
                elif not math.isfinite(float(val)):
                    raise ValueError(val)
            except ValueError as exc:
                raise TagError(f"{where}: invalid value for {key}: {val!r}") from exc
            recipe.params.append((key, val))
        else:
            raise TagError(f"{where}: unsupported Modelfile directive {directive}")
    if len(tags) != 1 or len(bases) != 1:
        raise TagError(
            f"{path.name}: expected exactly one '# Bakeoff tag: <tag>' comment and one FROM"
        )
    recipe.tag, recipe.base = tags[0], bases[0]
    validate_name(recipe.tag, path)
    if canonical(recipe.tag) == canonical(recipe.base):
        raise TagError(f"{path.name}: target tag must differ from its base model")
    return recipe


def load_recipes(directory: Path, only: str | None) -> list[Recipe]:
    if not directory.is_dir():
        raise TagError(f"Modelfile directory does not exist: {directory}")
    recipes: dict[str, Recipe] = {}
    for path in sorted(directory.glob("*.Modelfile")):
        if not path.is_file():
            continue
        recipe = parse_recipe(path)
        key = canonical(recipe.tag)
        if key in recipes:
            previous = recipes[key]
            if previous.path.read_bytes() != recipe.path.read_bytes():
                raise TagError(
                    f"Conflicting Modelfiles for {recipe.tag}: {previous.path.name}, {path.name}"
                )
            continue
        recipes[key] = recipe

    targets = [only] if only else list(DEFAULT_TAGS)
    selected: list[Recipe] = []
    for tag in targets:
        key = canonical(tag)
        if key not in recipes:
            available = ", ".join(r.tag for r in recipes.values()) or "none"
            raise TagError(f"No Modelfile for {tag} in {directory}. Available tags: {available}")
        selected.append(recipes[key])

    all_bases = {canonical(r.base) for r in recipes.values()}
    for recipe in selected:
        if canonical(recipe.tag) in all_bases:
            raise TagError(f"Target {recipe.tag} would overwrite a base model")
        for parent in {recipe.path.parent, Path.cwd()}:
            if (parent / recipe.base).exists():
                raise TagError(
                    f"{recipe.path.name}: FROM {recipe.base} also names a local filesystem path"
                )
    return selected


def run(args: list[str], *, interactive: bool = False) -> subprocess.CompletedProcess[str]:
    command = ["ollama", *args]
    try:
        if interactive:
            say("+ " + shlex.join(command))
            result = subprocess.run(command, check=False, stdin=subprocess.DEVNULL)
        else:
            result = subprocess.run(
                command,
                check=False,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=60,
            )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise TagError(f"Could not run {shlex.join(command)}: {exc}") from exc
    if result.returncode:
        detail = ""
        if not interactive:
            detail = "\n".join(s.strip() for s in (result.stderr, result.stdout) if s and s.strip())
        raise TagError(
            f"{shlex.join(command)} failed with exit code {result.returncode}"
            + (f": {detail}" if detail else "")
        )
    return result


def list_models() -> dict[str, Installed]:
    output = run(["list"]).stdout
    models: dict[str, Installed] = {}
    lines = output.splitlines()
    header_seen = False
    for line in lines:
        fields = line.split()
        if not fields:
            continue
        if fields[:2] == ["NAME", "ID"]:
            header_seen = True
            continue
        if not header_seen or len(fields) < 3:
            raise TagError(f"Unexpected output from ollama list: {line!r}")
        models[canonical(fields[0])] = Installed(
            name=fields[0], id=fields[1], remote=fields[2] == "-"
        )
    if not header_seen:
        # An empty listing is acceptable when Ollama prints nothing.
        if output.strip():
            raise TagError("Could not find the NAME/ID header in ollama list")
    return models


def show_modelfile(tag: str) -> tuple[str, list[tuple[str, str]]]:
    # Keep the full template and license text out of the summary. Parameter
    # lines inside those multiline blocks are ignored.
    output = run(["show", "--modelfile", tag]).stdout
    sources: list[str] = []
    params: list[tuple[str, str]] = []
    summary: list[str] = []
    in_block = False
    for raw in output.splitlines():
        line = raw.strip()
        if in_block:
            if '"""' in line:
                in_block = False
            continue
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 2)
        directive = parts[0].upper()
        if directive == "FROM" and len(parts) >= 2:
            sources.append(line.split(None, 1)[1])
            summary.append(line)
        elif directive == "PARAMETER" and len(parts) == 3:
            params.append((parts[1], parts[2]))
            summary.append(line)
        elif directive in {"RENDERER", "PARSER", "TEMPLATE", "SYSTEM", "LICENSE", "ADAPTER", "DRAFT"}:
            if directive in {"RENDERER", "PARSER"}:
                summary.append(line)
        if line.count('"""') % 2 == 1:
            in_block = True
    return "\n".join(summary), params if sources else []


def verify(recipe: Recipe) -> None:
    models = list_models()
    installed = models.get(canonical(recipe.tag))
    if installed is None:
        raise TagError(f"Verification failed: {recipe.tag} is absent from ollama list")
    if installed.remote:
        raise TagError(f"Verification failed: {recipe.tag} is a remote model")
    summary, actual = show_modelfile(recipe.tag)
    say(f"Found in ollama list: {installed.name} (ID {installed.id})")
    say(f"--- ollama show --modelfile {recipe.tag} ---")
    say(summary or "(no model or parameter lines)")
    say("---")

    for key, expected in recipe.params:
        values = [value for name, value in actual if name == key]
        if key == "stop":
            matches = any(value == expected or value == f'"{expected}"' for value in values)
        else:
            matches = len(values) == 1 and numeric_equal(values[0], expected)
        if not matches:
            raise TagError(
                f"Verification failed for {recipe.tag}: expected {key} {expected}, "
                f"found {values or 'nothing'}"
            )
    say(f"Verified: {recipe.tag}")


def report_digest(recipe: Recipe, base: Installed) -> None:
    if base.remote:
        raise TagError(f"Base model {base.name} is remote; a local model is required")
    say(f"Base model: {base.name} (ID {base.id})")
    if recipe.expected_base_id:
        actual = base.id.removeprefix("sha256:")
        if actual.startswith(recipe.expected_base_id):
            say(f"Base ID matches the #1577 study: {recipe.expected_base_id}")
        else:
            error(
                f"WARNING: {base.name} ID is {base.id}; #1577 recorded "
                f"{recipe.expected_base_id}. The mutable base tag differs from the earlier study."
            )


def execute(recipes: list[Recipe], *, dry_run: bool, pull: bool) -> int:
    if shutil.which("ollama") is None:
        if dry_run:
            error("Dry run: ollama is not installed; local model availability was not checked.")
            for recipe in recipes:
                say(
                    f"Would create: ollama create {shlex.quote(recipe.tag)} "
                    f"-f {shlex.quote(str(recipe.path))} (from {recipe.base})"
                )
            return 1
        raise TagError("ollama was not found on PATH")

    version = run(["--version"])
    version_text = "\n".join(
        s.strip() for s in (version.stdout, version.stderr) if s and s.strip()
    )
    say(f"Ollama version: {version_text}")
    match = re.search(r"ollama version is\s+(\S+)", version_text)
    if match and match.group(1) != "0.40.26":
        error(f"WARNING: these recipes were checked against Ollama 0.40.26; found {match.group(1)}.")

    models = list_models()
    missing: list[str] = []
    for recipe in recipes:
        key = canonical(recipe.base)
        if key not in models:
            if canonical_missing(recipe.base, missing):
                missing.append(recipe.base)
        elif models[key].remote:
            raise TagError(f"Base model {recipe.base} is remote; a local model is required")

    prefix = "[dry-run] " if dry_run else ""
    if missing:
        if not pull:
            error(
                "Missing base models:\n"
                + "\n".join(f"  - {name}" for name in missing)
                + "\nNo models were pulled or created. Install the missing models "
                "or rerun with --pull to download them."
            )
            if dry_run:
                for recipe in recipes:
                    say(
                        f"[dry-run] Planned: ollama create {shlex.quote(recipe.tag)} "
                        f"-f {shlex.quote(str(recipe.path))}"
                    )
            return 1
        for name in missing:
            if dry_run:
                say(f"[dry-run] Would run: ollama pull {shlex.quote(name)}")
            else:
                run(["pull", name], interactive=True)
        if not dry_run:
            models = list_models()
            still_missing = [name for name in missing if canonical(name) not in models]
            if still_missing:
                raise TagError(
                    "Still missing after pull: " + ", ".join(still_missing)
                    + ". No models were created."
                )

    reported: set[str] = set()
    for recipe in recipes:
        key = canonical(recipe.base)
        if key in models and key not in reported:
            report_digest(recipe, models[key])
            reported.add(key)

    for recipe in recipes:
        args = ["create", recipe.tag, "-f", str(recipe.path)]
        if canonical(recipe.tag) in models:
            say(
                f"{prefix}Target tag already exists: {recipe.tag} "
                f"(ID {models[canonical(recipe.tag)].id}); creation will replace it."
            )
        if dry_run:
            say(f"[dry-run] Would run: {shlex.join(['ollama', *args])}")
            say(f"[dry-run] Would verify with ollama list and ollama show --modelfile {recipe.tag}")
            continue
        run(args, interactive=True)
        verify(recipe)
    return 0


def canonical_missing(name: str, missing: list[str]) -> bool:
    return all(canonical(name) != canonical(item) for item in missing)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Create and verify local Ollama tags from *.Modelfile files. "
            "By default, process only the two new evaluation models: "
            + ", ".join(DEFAULT_TAGS)
            + ". The daily-driver tag is preserved unless explicitly selected with --only."
        )
    )
    parser.add_argument(
        "--modelfiles-dir",
        type=Path,
        default=Path(__file__).resolve().parent,
        help="directory containing the Modelfiles (default: directory containing this script)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="check Modelfiles and local Ollama inventory without pulling or creating models",
    )
    parser.add_argument(
        "--only",
        metavar="TAG",
        help="process only this target tag declared by a Modelfile in the selected directory",
    )
    parser.add_argument(
        "--pull",
        action="store_true",
        default=False,
        help="pull missing base models (default: do not pull)",
    )
    args = parser.parse_args(argv)
    try:
        recipes = load_recipes(args.modelfiles_dir.expanduser().resolve(), args.only)
        return execute(recipes, dry_run=args.dry_run, pull=args.pull)
    except (TagError, OSError, UnicodeError) as exc:
        error(f"Error: {exc}")
        return 1
    except KeyboardInterrupt:
        error("Interrupted.")
        return 130


if __name__ == "__main__":
    sys.exit(main())

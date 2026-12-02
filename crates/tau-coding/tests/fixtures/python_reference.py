"""Take the texts and names this version shares with the Python version out of its source.

    python3 python_reference.py /path/to/tau > python_reference.json

`/path/to/tau` is a checkout of huggingface/tau at the release the rewrite follows. Nothing
of it is imported or run: the files are parsed, and the constants in them are read. The test
in `src/python_reference.rs` holds this version to the result.
"""

import ast
import hashlib
import json
import pathlib
import subprocess
import sys


def value_of(node, names):
    """The value of a constant expression: literals, and names of other constants."""
    if isinstance(node, ast.Constant):
        return node.value
    if isinstance(node, ast.Name):
        return names[node.id]
    if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
        return names[f"{node.value.id}.{node.attr}"]
    if isinstance(node, ast.JoinedStr):
        return "".join(str(value_of(part, names)) for part in node.values)
    if isinstance(node, ast.FormattedValue):
        if node.conversion != -1 or node.format_spec is not None:
            raise ValueError("a formatted value with a conversion or a format")
        return value_of(node.value, names)
    if isinstance(node, ast.BinOp):
        left, right = value_of(node.left, names), value_of(node.right, names)
        operations = {ast.Add: lambda: left + right, ast.Sub: lambda: left - right, ast.Mult: lambda: left * right, ast.FloorDiv: lambda: left // right}
        return operations[type(node.op)]()
    if isinstance(node, (ast.Tuple, ast.List)):
        return [value_of(item, names) for item in node.elts]
    if isinstance(node, ast.Dict):
        return {value_of(key, names): value_of(value, names) for key, value in zip(node.keys, node.values)}
    raise ValueError(f"not a constant expression: {ast.dump(node)[:80]}")


def constants(tree):
    """The module's constants that are constant expressions, in the order they are defined."""
    names = {}
    for node in tree.body:
        targets = node.targets if isinstance(node, ast.Assign) else [node.target] if isinstance(node, ast.AnnAssign) and node.value else []
        for target in targets:
            if isinstance(target, ast.Name):
                try:
                    names[target.id] = value_of(node.value, names)
                except (ValueError, KeyError):
                    pass
    return names


def function(tree, name):
    return next(node for node in ast.walk(tree) if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == name)


def returned(tree, name, names):
    """What a function that only formats its argument returns."""
    statement = next(node for node in function(tree, name).body if isinstance(node, ast.Return))
    return value_of(statement.value, names)


def keyword(call, name, names):
    return value_of(next(item.value for item in call.keywords if item.arg == name), names)


def calls(tree, name):
    found = [node for node in ast.walk(tree) if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == name]
    return sorted(found, key=lambda node: node.lineno)


def template(node):
    """A string as its source writes it: what is put into it stands as `{expression}`."""
    if isinstance(node, ast.Constant):
        return node.value
    if isinstance(node, ast.JoinedStr):
        return "".join(part.value if isinstance(part, ast.Constant) else "{" + ast.unparse(part.value) + "}" for part in node.values)
    raise ValueError(f"not a string: {ast.dump(node)[:80]}")


def assigned(tree, name):
    """The expression a function gives a local name."""
    return next(node.value for node in ast.walk(tree) if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name) and node.targets[0].id == name)


def system_prompt(system, default_prompt):
    """The fixed texts of the system prompt and the order they stand in."""
    guidelines = [call.args[0].value for call in calls(function(system, "collect_prompt_guidelines"), "add") if isinstance(call.args[0], ast.Constant)]
    started_with = lambda text: next(
        template(node) for node in ast.walk(system) if isinstance(node, ast.JoinedStr) and isinstance(node.values[0], ast.Constant) and node.values[0].value.startswith(text)
    )
    content = lambda tree: next(item.value for item in calls(tree, "SystemPromptSource")[0].keywords if item.arg == "content")
    context, skills = function(system, "_project_context_sources"), function(system, "_skill_sources")
    skill = content(skills)
    return {
        # The fixed parts of the default prompt, in order. Between them stand the list of
        # tools, the guidelines and the paragraph about the documentation.
        "parts": [part.value for part in default_prompt.values if isinstance(part, ast.Constant)],
        "toolLine": template(function(system, "format_available_tools").body[1].value.elt),
        "noTools": function(system, "format_available_tools").body[2].value.orelse.value,
        "guidelineLine": template(next(node for node in ast.walk(function(system, "format_guidelines")) if isinstance(node, ast.JoinedStr))),
        # Before the tools' own guidelines: the first without tools for looking around, the
        # second with them. After the tools' own: the rest, in this order.
        "bashGuidelines": guidelines[:2],
        "generalGuidelines": guidelines[2:],
        "date": started_with("\nCurrent date: "),
        "workingDirectory": started_with("\nCurrent working directory: "),
        "projectInstructions": {
            "each": template(content(context)),
            "first": assigned(context, "prefix").body.value,
            "between": assigned(context, "suffix").orelse.value,
            "last": assigned(context, "suffix").body.value,
        },
        "skills": {
            "lines": [template(line) for line in assigned(skills, "entry").args[0].elts],
            "first": value_of(assigned(skills, "prefix"), {}),
            "between": skill.left.left.orelse.value,
            "last": skill.right.body.value,
            "noDescription": assigned(skills, "description").values[1].value,
        },
    }


def main(root):
    source = root / "src"
    parse = lambda path: ast.parse((source / path).read_text(encoding="utf-8"))
    window, branch, session = parse("tau_coding/context_window.py"), parse("tau_coding/branch_summary.py"), parse("tau_coding/session.py")
    memory, system, tools = parse("tau_agent/session/memory.py"), parse("tau_coding/system_prompt.py"), parse("tau_coding/tools.py")
    commands, rpc = parse("tau_coding/commands.py"), parse("tau_coding/rpc.py")
    window_names, branch_names, session_names, tool_names = constants(window), constants(branch), constants(session), constants(tools)

    naming = function(session, "_generate_session_name")
    request = next(node for node in naming.body if isinstance(node, ast.Assign) and node.targets[0].id == "prompt")
    default_prompt = next(node for node in ast.walk(system) if isinstance(node, ast.JoinedStr) and "You are an expert coding assistant" in ast.unparse(node))
    prompts = {
        "summarizationSystem": window_names["SUMMARIZATION_SYSTEM_PROMPT"],
        "branchSummarySystem": branch_names["BRANCH_SUMMARY_SYSTEM_PROMPT"],
        "summarization": window_names["SUMMARIZATION_PROMPT"],
        "updateSummarization": window_names["UPDATE_SUMMARIZATION_PROMPT"],
        "branchSummary": branch_names["BRANCH_SUMMARY_PROMPT"],
        "branchSummaryPreamble": branch_names["BRANCH_SUMMARY_PREAMBLE"],
        "sessionNameSystem": session_names["SESSION_NAME_SYSTEM_PROMPT"],
        "sessionNameRequest": value_of(request.value, {"first_message": "FIRST MESSAGE"}),
        "compactionSummaryForModel": returned(memory, "_format_compaction_summary", {"summary": "SUMMARY"}),
        "branchSummaryForModel": returned(memory, "_format_branch_summary", {"entry.summary": "SUMMARY"}),
        "systemPrompt": system_prompt(system, default_prompt),
    }
    tool_list = [
        {
            "name": keyword(call, "name", tool_names),
            "description": keyword(call, "description", tool_names),
            "promptSnippet": keyword(call, "prompt_snippet", tool_names),
            "promptGuidelines": keyword(call, "prompt_guidelines", tool_names),
            "inputSchema": keyword(call, "input_schema", tool_names),
        }
        for call in calls(tools, "ToolDefinition")
    ]
    slash = [{"name": keyword(call, "name", {}), "aliases": next((value_of(item.value, {}) for item in call.keywords if item.arg == "aliases"), [])} for call in calls(commands, "SlashCommand")]
    rpc_names = []
    for node in ast.walk(rpc):
        if isinstance(node, ast.Compare) and isinstance(node.left, ast.Name) and node.left.id == "command_type":
            for comparator in node.comparators:
                found = [item.value for item in comparator.elts] if isinstance(comparator, ast.Set) else [comparator.value]
                rpc_names.extend(name for name in found if isinstance(name, str) and name not in rpc_names)
    catalog = (source / "tau_coding/data/catalog.toml").read_text(encoding="utf-8")
    body = catalog[catalog.index("schema_version") :]
    commit = subprocess.run(["git", "-C", str(root), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    version = next(line.split('"')[1] for line in (root / "pyproject.toml").read_text(encoding="utf-8").splitlines() if line.startswith("version"))
    reference = {
        "source": {"repository": "huggingface/tau", "release": version, "commit": commit},
        "prompts": prompts,
        "tools": tool_list,
        "slashCommands": slash,
        "rpcCommands": sorted(rpc_names),
        # Everything of the catalog from its first setting on, which is all of it but the
        # comment at its top.
        "catalog": {"providers": body.count("[[providers]]"), "bodySha256": hashlib.sha256(body.encode("utf-8")).hexdigest()},
    }
    json.dump(reference, sys.stdout, indent=2, ensure_ascii=False, sort_keys=False)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main(pathlib.Path(sys.argv[1]).resolve())

"""Keep the authenticated tool manifest aligned with the runtime import graph."""
import ast
from pathlib import Path

PROJECT = Path(__file__).resolve().parents[1]
TOOLS = PROJECT / "tools"


def _parse(path):
    return ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def _is_python_entrypoint(tree):
    for statement in tree.body:
        if not isinstance(statement, ast.If):
            continue
        test = statement.test
        if isinstance(test, ast.Compare) and isinstance(test.left, ast.Name) \
                and test.left.id == "__name__" and len(test.ops) == 1 \
                and isinstance(test.ops[0], ast.Eq) and len(test.comparators) == 1 \
                and isinstance(test.comparators[0], ast.Constant) \
                and test.comparators[0].value == "__main__":
            return True
    return False


def _local_dependencies(tree, modules):
    dependencies = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            names = (alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            names = (node.module,)
        else:
            continue
        dependencies.update(name.split(".")[0] for name in names
                            if name.split(".")[0] in modules)
    return dependencies


def _runtime_tool_closure():
    paths = sorted(TOOLS.glob("*.py"))
    modules = {path.stem: path for path in paths}
    trees = {path: _parse(path) for path in paths}
    pending = [path for path in paths if _is_python_entrypoint(trees[path])]
    required = {path.name for path in TOOLS.glob("*.sh")}
    visited = set()
    while pending:
        path = pending.pop()
        if path in visited:
            continue
        visited.add(path)
        required.add(path.name)
        pending.extend(modules[name] for name in
                       _local_dependencies(trees[path], modules))
    return frozenset(required)


def _declared_required_tools():
    for statement in _parse(TOOLS / "closeout_fresh.py").body:
        if isinstance(statement, (ast.Assign, ast.AnnAssign)):
            targets = statement.targets if isinstance(statement, ast.Assign) else [statement.target]
            if any(isinstance(target, ast.Name) and target.id == "REQUIRED_TOOLS"
                   for target in targets):
                value = statement.value
                if isinstance(value, ast.Call) and isinstance(value.func, ast.Name) \
                        and value.func.id == "frozenset" and len(value.args) == 1:
                    return frozenset(ast.literal_eval(value.args[0]))
    raise AssertionError("REQUIRED_TOOLS must be a literal frozenset")


def test_required_tools_matches_runtime_dependency_closure():
    expected = _runtime_tool_closure()
    declared = _declared_required_tools()
    assert expected
    assert declared == expected, {
        "missing": sorted(expected - declared),
        "unexpected": sorted(declared - expected),
    }

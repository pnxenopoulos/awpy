"""Build the PyO3 docstring macro from the checked-in Python signatures."""

import ast
import os
import sys
from collections.abc import Iterator
from pathlib import Path


def docstrings(body: list[ast.stmt], prefix: str = "") -> Iterator[tuple[str, str]]:
    for node in body:
        if isinstance(node, (ast.ClassDef, ast.FunctionDef)):
            name = prefix + node.name
            if (doc := ast.get_docstring(node)) is not None:
                yield name, doc
            if isinstance(node, ast.ClassDef):
                yield from docstrings(node.body, name + ".")


if __name__ == "__main__":
    stub = Path(sys.argv[1]).read_text(encoding="utf-8")
    with (Path(os.environ["OUT_DIR"]) / "stub_docs.rs").open("w", encoding="utf-8") as out:
        print("macro_rules! stub_doc {", file=out)
        for name, doc in docstrings(ast.parse(stub).body):
            # Quote arbitrary text as a Rust raw string.
            hashes = "#"
            while '"' + hashes in doc:
                hashes += "#"
            print(f'    ("{name}") => {{ r{hashes}"{doc}"{hashes} }};', file=out)
        print("}", file=out)

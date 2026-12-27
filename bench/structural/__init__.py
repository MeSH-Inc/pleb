"""Dialect-invariant structural-binding scorers for pleb (docs/61 §5 E2)."""

from .code import CodeBlock, score_code_documents
from .links import ImageRef, LinkRef, score_link_documents, verify_presigned_custody
from .formulas import MathExpr, detect_double_backslash_macros, score_formula_lists, score_math_documents
from .tables import Table, extract_tables, score_table_documents

__all__ = [
    "CodeBlock",
    "ImageRef",
    "LinkRef",
    "MathExpr",
    "Table",
    "detect_double_backslash_macros",
    "extract_tables",
    "score_code_documents",
    "score_formula_lists",
    "score_link_documents",
    "score_math_documents",
    "score_table_documents",
    "verify_presigned_custody",
]

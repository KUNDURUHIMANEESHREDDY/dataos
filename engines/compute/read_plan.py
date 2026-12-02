"""Compile a restricted read-plan AST against a caller-authorized schema.

No SQL fragments from the plan are interpolated. This is a deliberately small
first slice, not a general SQL text parser. The caller must construct the schema
from datasets it has already authorized for the requesting principal.
"""
from __future__ import annotations

import math
from collections.abc import Mapping, Sequence
from typing import Any

MAX_COLUMNS = 128
MAX_FILTERS = 32
MAX_ORDER = 16
MAX_ROWS = 10_000
MAX_TEXT_BYTES = 16_384
_OPERATORS = {"eq": "=", "ne": "<>", "lt": "<", "le": "<=", "gt": ">", "ge": ">="}
_DIRECTIONS = {"asc": "ASC", "desc": "DESC"}


def _identifier(name: str) -> str:
    if not name or "\x00" in name:
        raise ValueError("Invalid schema identifier")
    return '"' + name.replace('"', '""') + '"'


def _keys(value: Any, allowed: set[str], required: set[str]) -> Mapping:
    if not isinstance(value, Mapping) or not required <= value.keys() or value.keys() - allowed:
        raise ValueError("Invalid read-plan object")
    return value


def _list(value: Any, maximum: int, *, required: bool = False) -> list:
    if not isinstance(value, list) or len(value) > maximum or (required and not value):
        raise ValueError("Invalid read-plan list")
    return value


def _scalar(value: Any) -> Any:
    if value is None or type(value) is bool:
        return value
    if type(value) is int and -(2**63) <= value < 2**63:
        return value
    if type(value) is float and math.isfinite(value):
        return value
    if isinstance(value, str) and len(value.encode("utf-8")) <= MAX_TEXT_BYTES:
        return value
    raise ValueError("Unsupported or oversized filter value")


def compile_read_plan(
    plan: Any, authorized_schema: Mapping[str, Sequence[str]],
) -> tuple[str, tuple[Any, ...]]:
    """Return generated SQL and bound parameters; reject every unknown AST node."""
    plan = _keys(plan, {"table", "columns", "filters", "order_by", "limit"},
                 {"table", "columns"})
    table = plan["table"]
    if not isinstance(table, str) or table not in authorized_schema:
        raise ValueError("Unknown or unauthorized dataset")
    available = authorized_schema[table]

    def column(name: Any) -> str:
        if not isinstance(name, str) or name not in available:
            raise ValueError("Unknown or unauthorized column")
        return _identifier(name)

    names = _list(plan["columns"], MAX_COLUMNS, required=True)
    projections = [column(name) for name in names]
    if len(set(projections)) != len(projections):
        raise ValueError("Duplicate selected column")
    sql = ["SELECT " + ", ".join(projections), "FROM " + _identifier(table)]
    params: list[Any] = []
    predicates = []
    for item in _list(plan.get("filters", []), MAX_FILTERS):
        item = _keys(item, {"column", "op", "value"}, {"column", "op", "value"})
        field = column(item["column"])
        operator = item["op"]
        if not isinstance(operator, str) or operator not in _OPERATORS:
            raise ValueError("Unsupported filter operator")
        value = _scalar(item["value"])
        if value is None:
            if operator not in {"eq", "ne"}:
                raise ValueError("Invalid null comparison")
            predicates.append(field + (" IS NULL" if operator == "eq" else " IS NOT NULL"))
        else:
            predicates.append(field + " " + _OPERATORS[operator] + " ?")
            params.append(value)
    if predicates:
        sql.append("WHERE " + " AND ".join(predicates))

    ordering = []
    for item in _list(plan.get("order_by", []), MAX_ORDER):
        item = _keys(item, {"column", "direction"}, {"column", "direction"})
        direction = item["direction"]
        if not isinstance(direction, str) or direction not in _DIRECTIONS:
            raise ValueError("Unsupported sort direction")
        ordering.append(column(item["column"]) + " " + _DIRECTIONS[direction])
    if ordering:
        sql.append("ORDER BY " + ", ".join(ordering))
    limit = plan.get("limit", MAX_ROWS)
    if type(limit) is not int or not 1 <= limit <= MAX_ROWS:
        raise ValueError("Invalid read-plan limit")
    sql.append("LIMIT ?")
    params.append(limit)
    return " ".join(sql), tuple(params)

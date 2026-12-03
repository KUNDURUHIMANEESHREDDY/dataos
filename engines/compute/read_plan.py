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
    """Compile projections, equality joins and grouped aggregates over authorized tables."""
    plan = _keys(plan, {"table", "columns", "filters", "order_by", "limit",
                        "joins", "aggregates", "group_by"}, {"table", "columns"})
    table = plan["table"]
    if not isinstance(table, str) or table not in authorized_schema:
        raise ValueError("Unknown or unauthorized dataset")
    active = {table}

    def column(ref: Any) -> tuple[str, str]:
        if isinstance(ref, str):
            owner, name = table, ref
        else:
            ref = _keys(ref, {"table", "column"}, {"table", "column"})
            owner, name = ref["table"], ref["column"]
        if (not isinstance(owner, str) or owner not in active
                or not isinstance(name, str) or name not in authorized_schema[owner]):
            raise ValueError("Unknown or unauthorized column")
        return owner, name

    def qualified(ref: tuple[str, str]) -> str:
        return ".".join(_identifier(part) for part in ref)

    joins = []
    for item in _list(plan.get("joins", []), 4):
        item = _keys(item, {"table", "kind", "left", "right"}, {"table", "kind", "left", "right"})
        target = item["table"]
        kind = item["kind"]
        if (not isinstance(target, str) or target not in authorized_schema or target in active
                or not isinstance(kind, str) or kind not in {"inner", "left"}):
            raise ValueError("Invalid or unauthorized join")
        left = column(item["left"])
        active.add(target)
        right = column(item["right"])
        if right[0] != target:
            raise ValueError("Join must connect a new table to an existing table")
        joins.append(("INNER JOIN" if kind == "inner" else "LEFT JOIN")
                     + " " + _identifier(target) + " ON "
                     + qualified(left) + " = " + qualified(right))

    selected = [column(ref) for ref in _list(plan["columns"], MAX_COLUMNS)]
    aggregates = _list(plan.get("aggregates", []), 32)
    groups = [column(ref) for ref in _list(plan.get("group_by", []), 32)]
    if not selected and not aggregates:
        raise ValueError("At least one projection required")
    if len(set(groups)) != len(groups):
        raise ValueError("Duplicate grouping column")
    if aggregates or groups:
        if set(selected) != set(groups):
            raise ValueError("Nonaggregate projections must exactly match grouping columns")

    output_names = set()
    projections = []
    def reserve(name: str) -> None:
        if name.lower() in output_names:
            raise ValueError("Duplicate selected column")
        output_names.add(name.lower())

    for ref in selected:
        reserve(ref[1])
        projections.append(qualified(ref))
    aggregate_aliases = set()
    for item in aggregates:
        item = _keys(item, {"fn", "column", "as"}, {"fn", "as"})
        fn, alias = item["fn"], item["as"]
        if not isinstance(fn, str) or fn not in {"count", "sum", "avg", "min", "max"}:
            raise ValueError("Unsupported aggregate")
        if not isinstance(alias, str) or not alias or len(alias.encode("utf-8")) > 128:
            raise ValueError("Invalid aggregate alias")
        reserve(alias)
        aggregate_aliases.add(alias)
        if "column" not in item:
            if fn != "count":
                raise ValueError("Aggregate requires a column")
            expression = "*"
        else:
            expression = qualified(column(item["column"]))
        projections.append(fn.upper() + "(" + expression + ") AS " + _identifier(alias))

    sql = ["SELECT " + ", ".join(projections), "FROM " + _identifier(table), *joins]
    params: list[Any] = []
    predicates = []
    for item in _list(plan.get("filters", []), MAX_FILTERS):
        item = _keys(item, {"column", "op", "value"}, {"column", "op", "value"})
        field = qualified(column(item["column"]))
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
    if groups:
        sql.append("GROUP BY " + ", ".join(qualified(ref) for ref in groups))

    ordering = []
    for item in _list(plan.get("order_by", []), MAX_ORDER):
        item = _keys(item, {"column", "direction"}, {"column", "direction"})
        direction = item["direction"]
        if not isinstance(direction, str) or direction not in _DIRECTIONS:
            raise ValueError("Unsupported sort direction")
        key = item["column"]
        if isinstance(key, str) and key in aggregate_aliases:
            expression = _identifier(key)
        else:
            ref = column(key)
            if (aggregates or groups) and ref not in groups:
                raise ValueError("Cannot sort aggregate results by ungrouped column")
            expression = qualified(ref)
        ordering.append(expression + " " + _DIRECTIONS[direction])
    if ordering:
        sql.append("ORDER BY " + ", ".join(ordering))
    limit = plan.get("limit", MAX_ROWS)
    if type(limit) is not int or not 1 <= limit <= MAX_ROWS:
        raise ValueError("Invalid read-plan limit")
    sql.append("LIMIT ?")
    params.append(limit)
    return " ".join(sql), tuple(params)

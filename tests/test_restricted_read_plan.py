import sqlite3

import pytest

from engines.compute.read_plan import compile_read_plan


def test_authorized_projection_filter_order_limit():
    plan = {
        "table": "orders", "columns": ["name", "amount"],
        "filters": [{"column": "amount", "op": "ge", "value": 5}],
        "order_by": [{"column": "amount", "direction": "desc"}], "limit": 1,
    }
    sql, params = compile_read_plan(plan, {"orders": ["name", "amount"]})
    with sqlite3.connect(":memory:") as db:
        db.execute("CREATE TABLE orders (name TEXT, amount INTEGER)")
        db.executemany("INSERT INTO orders VALUES (?, ?)", [("a", 5), ("b", 9)])
        assert db.execute(sql, params).fetchall() == [("b", 9)]


def test_values_are_bound_and_identifier_quotes_are_preserved():
    value = "O'Reilly"
    sql, params = compile_read_plan({
        "table": 'report"2026', "columns": ["name"],
        "filters": [{"column": "name", "op": "eq", "value": value}],
    }, {'report"2026': ["name"]})
    assert value not in sql
    with sqlite3.connect(":memory:") as db:
        db.execute('CREATE TABLE "report""2026" (name TEXT)')
        db.execute('INSERT INTO "report""2026" VALUES (?)', (value,))
        assert db.execute(sql, params).fetchall() == [(value,)]


@pytest.mark.parametrize("plan", [
    {"table": "private", "columns": ["name"]},
    {"table": "orders", "columns": ["unknown"]},
    {"table": "orders", "columns": ["name", "name"]},
    {"table": "orders", "columns": []},
    {"table": "orders", "columns": ["name"], "limit": True},
    {"table": "orders", "columns": ["name"], "limit": 10001},
    {"table": "orders", "columns": ["name"], "extra": "unexpected"},
    {"table": "orders", "columns": ["name"], "filters": [{"column": "name", "op": "unknown", "value": "x"}]},
    {"table": "orders", "columns": ["name"], "filters": [{"column": "name", "op": "eq", "value": {"x": 1}}]},
    {"table": "orders", "columns": ["name"], "order_by": [{"column": "name", "direction": "unknown"}]},
    {"table": "orders", "columns": ["name"], "filters": [{"column": "name", "op": "lt", "value": None}]},
])
def test_reject_unknown_or_unsupported_plan_nodes(plan):
    with pytest.raises(ValueError):
        compile_read_plan(plan, {"orders": ["name"]})


def test_null_comparison():
    sql, params = compile_read_plan({
        "table": "orders", "columns": ["name"],
        "filters": [{"column": "name", "op": "eq", "value": None}],
    }, {"orders": ["name"]})
    assert '"name" IS NULL' in sql
    assert params == (10000,)

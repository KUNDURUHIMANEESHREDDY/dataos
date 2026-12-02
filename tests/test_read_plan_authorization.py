"""Exercise the authenticated read-plan route against real SQLite datasets."""
import importlib

import pytest
from fastapi.testclient import TestClient

from core.object.model import DataObject, ObjectType
from core.permissions.auth import UserStore, issue_jwt
from core.permissions.policy import Role
import backend.authorization as authorization

app_module = importlib.import_module("backend.app")


@pytest.fixture
def scoped_client(monkeypatch, tmp_path):
    monkeypatch.setenv("DATAOS_JWT_SECRET", "test-read-plan-key-" + "x" * 40)
    store = UserStore(db_path=str(tmp_path / "users.db"))
    alice = store.register("alice", "alice@example.test", "password123", role=Role.ANALYST.value)
    bob = store.register("bob", "bob@example.test", "password123", role=Role.ANALYST.value)
    viewer = store.register("viewer", "viewer@example.test", "password123", role=Role.VIEWER.value)
    monkeypatch.setattr(authorization, "_user_store", store)
    monkeypatch.setattr(app_module, "get_user_store", lambda: store)

    def dataset(name, owner, readers, writers):
        return DataObject(
            type=ObjectType.DATASET.value,
            properties={"table_name": name},
            content=[{"value": name}],
            permissions={"owner": owner, "read": readers, "write": writers},
        )

    objects = [
        dataset("alice_private", alice.id, [], []),
        dataset("bob_private", bob.id, [], [alice.id]),
        dataset("shared_with_alice", bob.id, [alice.id], []),
        dataset("public_dataset", bob.id, ["*"], []),
    ]
    monkeypatch.setattr(app_module.dataos.storage, "list_objects", lambda **kwargs: objects)
    def headers(user):
        return {"Authorization": "Bearer " + issue_jwt(user.id, user.role)}
    try:
        yield TestClient(app_module.app), headers(alice), headers(bob), headers(viewer)
    finally:
        store.close()


def test_read_plan_principal_isolation(scoped_client):
    client, alice, bob, _ = scoped_client
    def read(table, headers):
        return client.post("/api/compute/read-plan", json={"table": table, "columns": ["value"]}, headers=headers)
    for table in ("alice_private", "shared_with_alice", "public_dataset"):
        response = read(table, alice)
        assert response.status_code == 200, response.text
        assert response.json()["rows"] == [{"value": table}]
        assert "bob_private" not in response.json()["registered_tables"]
    for table in ("bob_private", "missing_table"):
        response = read(table, alice)
        assert response.status_code == 422, response.text
        assert response.json() == {"detail": "Invalid or unauthorized read plan"}
    assert read("bob_private", bob).status_code == 200
    assert read("alice_private", bob).status_code == 422


def test_read_plan_requires_identity_and_capability(scoped_client):
    client, _, _, viewer = scoped_client
    plan = {"table": "public_dataset", "columns": ["value"]}
    assert client.post("/api/compute/read-plan", json=plan).status_code == 401
    assert client.post("/api/compute/read-plan", json=plan, headers=viewer).status_code == 403


def test_agent_read_plan_uses_user_scope_and_rejects_legacy_sql(scoped_client):
    client, alice, _, viewer = scoped_client

    def invoke(params, headers=None, agent="agent_analysis"):
        return client.post("/api/agents/execute", json={
            "agent_id": agent, "capability": "query_sql", "params": params,
        }, headers=headers)

    plan = {"table": "shared_with_alice", "columns": ["value"]}
    response = invoke({"read_plan": plan}, alice)
    assert response.status_code == 200, response.text
    assert response.json()["output"]["rows"] == [{"value": "shared_with_alice"}]
    assert invoke({"read_plan": {**plan, "table": "bob_private"}}, alice).status_code == 422
    assert invoke({"query": "SELECT 1"}, alice).status_code == 422
    assert invoke({"read_plan": plan, "query": "SELECT 1"}, alice).status_code == 422
    assert invoke({"read_plan": plan}, viewer).status_code == 403
    assert invoke({"read_plan": plan}).status_code == 401
    assert invoke({"read_plan": plan}, alice, agent="agent_report").status_code == 403

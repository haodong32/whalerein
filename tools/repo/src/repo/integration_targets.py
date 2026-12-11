"""Public Linux test leaves, their collection paths, and their build inputs."""

from dataclasses import dataclass
from pathlib import Path

from .errors import UsageError


@dataclass(frozen=True)
class Leaf:
    modules: tuple[str, ...]
    artifacts: tuple[str, ...]

    @property
    def paths(self):
        return tuple(f"tests/integration/cases/test_{name}.py" for name in self.modules)


SCENARIO = ("access", "broker-plugin", "node-dependencies")
CLI = (*SCENARIO, "cli")
LEAVES = {
    "protocol-vectors": Leaf(
        ("acc02_host_auth_vectors", "observation_artifact", "proto_compat", "protocol"),
        ("node-dependencies", "noise-peer", "proto-peer"),
    ),
    "storage": Leaf(("storage",), ("storage-tests",)),
    "transport": Leaf(
        (
            "relay_authorization",
            "relay_transport",
            "transport",
            "transport_presence",
            "transport_tls",
        ),
        (*CLI, "mqtt-driver", "broker-tests", "server-tests", "identity-host", "dsh-host"),
    ),
    "chain": Leaf(
        (
            "approval_lifecycle",
            "approval_restart",
            "chain",
            "chain_forwarding_recovery",
            "journeys",
            "relay_chain",
            "stream_reconnect",
            "two_node_operation",
            "wait_deadline",
        ),
        (*CLI, "delivery-driver", "wait-driver", "dsh-host"),
    ),
    "native-dsh": Leaf(
        (
            "native_bundle_provenance",
            "native_client_recovery",
            "gx_workflows",
            "journeys_native",
            "multihost_routing",
            "native_delivery_production_construction",
            "native_dsh_creation",
            "native_dsh_delivery",
            "native_dsh_fork",
            "native_dsh_lifecycle",
            "native_dsh_models",
            "native_dsh_questions",
            "native_dsh_transcript",
            "native_dsh_wait",
            "native_presence",
            "native_revoked_identity",
            "native_settings",
            "pair_offline_host_revocation",
            "primary_host_repair",
        ),
        (*CLI, "dsh-host"),
    ),
}
TARGETS = tuple(LEAVES)


def select_leaves(target):
    if target in (None, "integration"):
        return TARGETS
    if target == "protocol":
        return ("protocol-vectors",)
    if target in LEAVES:
        return (target,)
    raise UsageError(f"Unknown Linux integration target: {target}")


def collection_paths(target):
    return tuple(sorted(path for name in select_leaves(target) for path in LEAVES[name].paths))


def selected_artifacts(target):
    return tuple(
        dict.fromkeys(
            artifact for name in select_leaves(target) for artifact in LEAVES[name].artifacts
        )
    )


def validate_inventory(root: Path):
    defined = collection_paths("integration")
    actual = {
        path.relative_to(root).as_posix() for path in root.glob("tests/integration/cases/test_*.py")
    }
    if len(defined) != len(set(defined)) or set(defined) != actual:
        raise UsageError(
            "Linux integration leaves must cover every test module exactly once "
            f"(unregistered: {sorted(actual.difference(defined))}, "
            f"missing: {sorted(set(defined).difference(actual))})"
        )

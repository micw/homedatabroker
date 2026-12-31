"""Offline Helm acceptance: python3 tests/chart.py (requires Helm and PyYAML)."""

import base64
import subprocess
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]
SOLAR = yaml.safe_load((ROOT / "tests/fixtures/solar.yaml").read_text())
IMAGE = {"tag": "master"}


def template(release, values):
    return subprocess.run(
        ["helm", "template", release, ROOT / "helm/homedatabroker", "-f", "-"],
        input=yaml.safe_dump(values), text=True, capture_output=True, timeout=30,
    )


class Chart(unittest.TestCase):
    def render(self, release, **values):
        result = template(release, {"image": IMAGE, **values})
        self.assertEqual(result.returncode, 0, result.stderr)
        docs = [doc for doc in yaml.safe_load_all(result.stdout) if doc]
        deployment, = [d for d in docs if d["kind"] == "Deployment"]
        spec = deployment["spec"]
        self.assertEqual(spec["replicas"], 1)
        self.assertEqual(spec["strategy"]["type"], "Recreate")
        selector = spec["selector"]["matchLabels"]
        self.assertEqual(selector["app.kubernetes.io/instance"], release)
        self.assertLessEqual(selector.items(), spec["template"]["metadata"]["labels"].items())

        push_ports = values.get("pushPorts", [])
        kinds = ["Deployment"]
        if "config" in values:
            kinds.append("Secret")
        if push_ports:
            kinds.append("Service")
            service, = [d for d in docs if d["kind"] == "Service"]
            self.assertEqual(service["spec"], {
                "type": "ClusterIP",
                "selector": selector,
                "ports": [
                    {"name": f"push-{p}", "protocol": "TCP", "port": p, "targetPort": p}
                    for p in push_ports
                ],
            })
        self.assertCountEqual([d["kind"] for d in docs], kinds)

        pod = spec["template"]["spec"]
        container, = pod["containers"]
        self.assertEqual(container["args"], [
            "run", "--config", "/app/config.yaml", "--health-listen", "0.0.0.0:8080",
        ])
        ports = {p["name"]: p["containerPort"] for p in container.get("ports", [])}
        for probe, path in [("livenessProbe", "/health/live"), ("readinessProbe", "/health/ready")]:
            get = container[probe]["httpGet"]
            self.assertEqual(get["path"], path)
            self.assertEqual(ports.get(get["port"], get["port"]), 8080)

        mount, = [m for m in container["volumeMounts"] if m["mountPath"] == "/app/config.yaml"]
        self.assertEqual(mount["subPath"], "config.yaml")
        self.assertIs(mount["readOnly"], True)
        volume, = [v for v in pod["volumes"] if v["name"] == mount["name"]]
        self.assertNotIn("ConfigMap", [d["kind"] for d in docs])
        secrets = [d for d in docs if d["kind"] == "Secret"]
        source = volume["secret"]
        if "config" in values:
            config, = secrets
            self.assertEqual(config["type"], "Opaque")
            document = base64.b64decode(config["data"]["config.yaml"], validate=True)
            self.assertEqual(yaml.safe_load(document), values["config"])
            self.assertEqual(source["secretName"], config["metadata"]["name"])
        else:
            self.assertEqual(secrets, [])
            self.assertEqual(source["secretName"], values["existingSecret"])
        if "items" in source:
            self.assertIn({"key": "config.yaml", "path": "config.yaml"}, source["items"])
        return deployment, container, source

    def test_inline_releases(self):
        first, container, config = self.render("primary", config=SOLAR)
        shadow = {**SOLAR, "sources": [{**SOLAR["sources"][0], "mqttHost": "other.invalid"}]}
        second, _, other = self.render("shadow", config=shadow)
        self.assertNotEqual(first["metadata"]["name"], second["metadata"]["name"])
        self.assertNotEqual(config["secretName"], other["secretName"])
        self.assertEqual(container["image"], "ghcr.io/micw/homedatabroker:master")
        def checksum(deployment):
            return deployment["spec"]["template"]["metadata"]["annotations"]["confighash"]
        self.assertNotEqual(checksum(first), checksum(second))
        self.assertFalse(first["spec"]["template"]["spec"]["automountServiceAccountToken"])
        self.assertTrue(container["securityContext"]["readOnlyRootFilesystem"])

    def test_inline_credential_change_rolls_pod_without_plaintext_in_manifest(self):
        def revision(password):
            config = {**SOLAR, "sources": [{**SOLAR["sources"][0], "mqttPassword": password}]}
            deploy, _, _ = self.render("demo", config=config)
            self.assertNotIn(password, template("demo", {"image": IMAGE, "config": config}).stdout)
            return deploy["spec"]["template"]["metadata"]["annotations"]["confighash"]
        self.assertNotEqual(revision("synthetic:first"), revision("synthetic:second"))

    def test_secret_and_overrides(self):
        deployment, container, _ = self.render(
            "shadow", existingSecret="external-config", fullnameOverride="bridge",
            nameOverride="collector", podAnnotations={"revision": "v2"},
            image={"repository": "registry.invalid/broker", "tag": "v2", "pullPolicy": "Never"},
            resources={"requests": {"cpu": "75m"}}, podSecurityContext={"fsGroup": 1234},
            securityContext={"runAsUser": 5678},
        )
        self.assertEqual(deployment["metadata"]["name"], "bridge")
        pod = deployment["spec"]["template"]
        self.assertEqual(pod["metadata"]["labels"]["app.kubernetes.io/name"], "collector")
        self.assertEqual(pod["metadata"]["annotations"]["revision"], "v2")
        self.assertEqual(pod["spec"]["securityContext"]["fsGroup"], 1234)
        self.assertEqual(container["securityContext"]["runAsUser"], 5678)
        self.assertEqual(container["resources"]["requests"]["cpu"], "75m")
        self.assertEqual(container["image"], "registry.invalid/broker:v2")
        self.assertEqual(container["imagePullPolicy"], "Never")

    def test_push_ports(self):
        defaults = self.render("demo", existingSecret="external-config")
        for ports in [[], [8081], [8081, 8082], [1024, 65535]]:
            with self.subTest(ports=ports):
                rendered = self.render("demo", existingSecret="external-config", pushPorts=ports)
                self.assertEqual(rendered, defaults)
        self.render("inline", config=SOLAR, pushPorts=[8081])

    def test_push_service_names_survive_normalization(self):
        names = set()
        for release in ['a.b', 'a-b', 'a' * 52 + 'b', 'a' * 52 + 'c']:
            result = template(release, {'image': IMAGE, 'existingSecret': 'external', 'pushPorts': [8081]})
            self.assertEqual(result.returncode, 0, result.stderr)
            name, = [d['metadata']['name'] for d in yaml.safe_load_all(result.stdout)
                     if d and d['kind'] == 'Service']
            self.assertLessEqual(len(name), 63)
            self.assertRegex(name, r'^push-[a-z0-9-]+[a-z0-9]$')
            names.add(name)
        self.assertEqual(len(names), 4)

    def test_invalid_push_ports(self):
        for ports in [None, False, {}, 8081, ["8081"], [8081.5], [0], [1023], [65536],
                      [8081, 8080], [8081, 8081]]:
            with self.subTest(ports=ports):
                result = template("demo", {"image": IMAGE, "existingSecret": "external-config",
                                           "pushPorts": ports})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("pushPorts", result.stderr)

    def test_invalid_values(self):
        for values in [
            {"image": IMAGE},
            {"image": IMAGE, "existingSecret": "bad..name"},
            {"image": IMAGE, "config": SOLAR, "existingSecret": "external-config"},
            {"config": SOLAR},
        ]:
            with self.subTest(keys=list(values)):
                self.assertNotEqual(template("shadow", values).returncode, 0)


if __name__ == "__main__":
    unittest.main()

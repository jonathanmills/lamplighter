# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Demo Policy Editor policy for screenshots: "stale_genomics", saved by
dave through the editor (so it is checked by the real parser and written
to the dev managed directory). Replaces an existing one of that name.
Run inside the webui container (devenv.sh shots does)."""

from lamplighter_webui.config import load_settings
from lamplighter_webui.db import make_engine
from lamplighter_webui.policyeditor.schema import PolicyDoc
from lamplighter_webui.policyeditor_api import make_editor

DEMO = {
    "id": "stale_genomics", "type": "report", "description": "Large genomics files nobody has read for 90 days",
    "rules": [
        {"name": "stale_large", "fileclasses": ["genomics"],
         "condition": {"match": "all", "items": [
             {"attr": "last_access", "op": ">", "value": "90d"},
             {"attr": "size", "op": ">=", "value": "1GB"},
             {"match": "any", "items": [{"attr": "name", "op": "==", "value": "*.bam"},
                                        {"attr": "owner", "op": "==", "value": "frank"}]}]}},
        {"name": "outsized", "fileclasses": ["outsized"], "condition": {"items": []}},
    ],
    "triggers": [{"kind": "periodic", "check_interval": "6h"},
                 {"kind": "global_usage", "check_interval": "15min", "high_pct": 85, "low_pct": 75}],
    "params": {"max_action_count": 10000},
}

settings = load_settings()
ed = make_editor(settings, make_engine(settings.store))
doc = PolicyDoc.model_validate(DEMO)
old = ed.repo.get(doc.id)
if old is not None:
    ed.delete(doc.id, old.revision, "dave")
r = ed.save(doc, None, "dave")
print("seeded policy", doc.id, "saved" if r["saved"] else r["check"])

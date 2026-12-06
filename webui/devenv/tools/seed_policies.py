# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Demo Policy Editor policies for screenshots, saved by dave through the
editor (checked by the real parser): "stale_genomics" (a report, written to
the dev managed directory) and "purge_old_genomics" (a purge draft awaiting
a second person's approval, so never written). Replaces existing ones.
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

# A purge draft by dave, waiting for a second person (the approval screenshots).
# A draft is never written to disk, so it deletes nothing.
PURGE = {
    "id": "purge_old_genomics", "type": "purge", "description": "Small genomics files unread for 3 years",
    "rules": [{"name": "old_small", "fileclasses": ["genomics"], "condition": {"items": [
        {"attr": "last_access", "op": ">", "value": "3y"}, {"attr": "size", "op": "<", "value": "1GB"}]}}],
    "triggers": [{"kind": "global_usage", "check_interval": "15min", "high_pct": 90, "low_pct": 80}],
    "params": {"max_action_count": 50000, "max_action_volume": "1TB"},   # bounded: any approver
}

settings = load_settings()
ed = make_editor(settings, make_engine(settings.store))
for raw in (DEMO, PURGE):
    doc = PolicyDoc.model_validate(raw)
    old = ed.repo.get(doc.id)
    if old is not None:
        ed.delete(doc.id, old.revision, "dave")
    r = ed.save(doc, None, "dave")
    print("seeded policy", doc.id, "saved" if r["saved"] else r["check"],
          "(awaiting approval)" if r.get("pending_approval") else "")

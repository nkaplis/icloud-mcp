"""Drive the icloud-mcp binary over stdio with JSON-RPC and exercise every tool.

Usage: mcp_e2e.py <path-to-icloud-mcp> <server-stderr-log>  (normally run via e2e_radicale.sh)
"""
import base64, json, os, subprocess, sys, urllib.request

BIN = sys.argv[1]
env = dict(os.environ,
           ICLOUD_USERNAME="nikos", ICLOUD_APP_PASSWORD="secret",
           ICLOUD_CALDAV_URL=os.environ.get("ICLOUD_CALDAV_URL", "http://127.0.0.1:5232/"),
           ICLOUD_MCP_TIMEZONE="Europe/London", RUST_LOG="info",
           ICLOUD_MCP_ALLOW_INVITATIONS="true", ICLOUD_MCP_ORGANIZER_EMAIL="nikos@example.com")
CALDAV_URL = env["ICLOUD_CALDAV_URL"].rstrip("/")
proc = subprocess.Popen([BIN], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(sys.argv[2], "w"), env=env, text=True, bufsize=1)
_id = 0

def send(method, params=None, notify=False):
    global _id
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        msg["params"] = params
    if not notify:
        _id += 1
        msg["id"] = _id
    proc.stdin.write(json.dumps(msg) + "\n"); proc.stdin.flush()
    if notify:
        return None
    while True:
        line = proc.stdout.readline()
        if not line:
            raise SystemExit("server closed stdout")
        resp = json.loads(line)
        if resp.get("id") == _id:
            return resp

def call(tool, args=None):
    resp = send("tools/call", {"name": tool, "arguments": args or {}})
    if "error" in resp:
        raise SystemExit(f"{tool}: protocol error {resp['error']}")
    result = resp["result"]
    text = result["content"][0]["text"] if result.get("content") else ""
    if result.get("isError"):
        return None, text
    return result.get("structuredContent") or json.loads(text), None

def ok(tool, args=None):
    value, err = call(tool, args)
    assert not err, f"{tool}: {err}"
    return value

def fails(tool, args, *needles):
    value, err = call(tool, args)
    assert err, f"{tool} unexpectedly succeeded: {value}"
    for needle in needles:
        assert needle in err, f"{tool}: expected '{needle}' in error: {err}"
    return err

init = send("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}})
print("initialize ->", json.dumps(init["result"]["serverInfo"]), "| instructions:", init["result"].get("instructions", "")[:80], "...")
send("notifications/initialized", notify=True)

tools = send("tools/list")["result"]["tools"]
print("tools:", [t["name"] for t in tools])
for t in tools:
    assert "inputSchema" in t and t.get("description"), t["name"]
    assert "outputSchema" in t, f"{t['name']} lacks outputSchema"

cals = ok("list_calendars")
print("calendars:", [(c["id"], c["name"], c["read_only"], c["supports_events"]) for c in cals["calendars"]], "tz", cals["timezone"])
home = next(c for c in cals["calendars"] if c["name"] == "Home")

created = ok("create_event", {"calendar_id": "Home", "summary": "Standup, daily", "start": "2026-11-16T09:00", "end": "2026-11-16T09:15",
                              "location": "Zoom", "description": "Line one\nLine two; with punctuation",
                              "recurrence": "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;COUNT=10", "reminders_minutes_before": [5]})
ev = created["event"]; print("created:", ev["id"], ev["start"], ev["end"], ev["recurring"], ev["recurrence_rule"], created["scope"])
assert ev["start"] == "2026-11-16T09:00:00Z" and ev["recurring"] and created["scope"] == "series"
assert ev["reminders_minutes_before"] == [5], ev

allday = ok("create_event", {"calendar_id": home["id"], "summary": "Conference", "start": "2026-11-18", "end": "2026-11-20"})
print("created all-day:", allday["event"]["start"], allday["event"]["end"], allday["event"]["all_day"])

fails("create_event", {"calendar_id": "Home", "summary": "Bad", "start": "2026-11-18T10:00", "end": "2026-11-18"}, "date-time end")
fails("create_event", {"calendar_id": "Home", "summary": "Bad", "start": "2026-11-18T10:00", "url": "https://x.example/\r\nATTENDEE:mailto:a@b"}, "control characters")
print("rejected mixed kinds and a hostile url")

listed = ok("list_events", {"start": "2026-11-16", "end": "2026-11-23"})
print("list_events:", listed["count"], [(e["summary"], e["start"]) for e in listed["events"]])
summaries = [e["summary"] for e in listed["events"]]
assert summaries.count("Standup, daily") == 5, summaries
assert "Conference" in summaries
occ = [e for e in listed["events"] if e["summary"] == "Standup, daily"][2]
assert occ["recurrence_id"] == "2026-11-18T09:00:00Z", occ

# An explicit window: the default one is relative to today, and these events are not.
found = ok("search_events", {"query": "punctuation", "start": "2026-11-01", "end": "2026-12-01"})
print("search:", found["count"], "(limited to window)")
assert found["count"] >= 1

got = ok("get_event", {"calendar_id": "Home", "event_id": ev["id"]})
assert got["id"] == ev["id"] and "BEGIN:VCALENDAR" in got["ical"]
assert got["description"] == "Line one\nLine two; with punctuation", got["description"]
print("get_event ok; description round-tripped")

fails("update_event", {"calendar_id": "Home", "event_id": ev["id"], "start": "2026-11-18T10:00"}, "recurrence_id", "whole_series")
print("scope-less edit of a series refused")

one = ok("update_event", {"calendar_id": "Home", "event_id": ev["id"], "recurrence_id": occ["recurrence_id"], "start": "2026-11-18T10:00", "summary": "Standup (late)"})
assert one["scope"] == "occurrence" and one["event"]["start"] == "2026-11-18T10:00:00Z" and one["event"]["end"] == "2026-11-18T10:15:00Z", one
listed = ok("list_events", {"start": "2026-11-16", "end": "2026-11-23", "calendar_id": "Home"})
starts = sorted(e["start"] for e in listed["events"] if e["recurring"])
assert starts == ["2026-11-16T09:00:00Z", "2026-11-17T09:00:00Z", "2026-11-18T10:00:00Z", "2026-11-19T09:00:00Z", "2026-11-20T09:00:00Z"], starts
print("moved one occurrence:", starts)

gone = ok("delete_event", {"calendar_id": "Home", "event_id": ev["id"], "recurrence_id": "2026-11-19"})
assert gone["scope"] == "occurrence" and gone["recurrence_id"] == "2026-11-19T09:00:00Z", gone
listed = ok("list_events", {"start": "2026-11-16", "end": "2026-11-23", "calendar_id": "Home"})
assert len([e for e in listed["events"] if e["recurring"]]) == 4, listed
print("removed one occurrence by date")

upd = ok("update_event", {"calendar_id": "Home", "event_id": ev["id"], "whole_series": True, "start": "2026-11-16T10:00", "location": "", "summary": "Standup (moved)"})
print("updated series:", upd["event"]["start"], upd["event"]["end"], upd["event"].get("location"), upd["scope"])
assert upd["scope"] == "series" and upd["event"]["start"] == "2026-11-16T10:00:00Z" and upd["event"]["end"] == "2026-11-16T10:15:00Z" and "location" not in upd["event"]
listed = ok("list_events", {"start": "2026-11-16", "end": "2026-11-23", "calendar_id": "Home"})
starts = sorted(e["start"] for e in listed["events"] if e["recurring"])
assert starts == ["2026-11-16T10:00:00Z", "2026-11-17T10:00:00Z", "2026-11-18T10:00:00Z", "2026-11-20T10:00:00Z"], starts
print("series moved; skipped day stays skipped, override still attached")

got2 = ok("get_event", {"calendar_id": "Home", "event_id": ev["id"]})
assert "SEQUENCE:" in got2["ical"] and "BEGIN:VALARM" in got2["ical"] and "EXDATE" in got2["ical"], got2["ical"]
assert got2["ical"].count("RECURRENCE-ID") == 1, got2["ical"]

fails("update_event", {"calendar_id": "Home", "event_id": ev["id"]}, "nothing to update")
fails("get_event", {"calendar_id": "Home", "event_id": "does-not-exist"}, "not found")
fails("get_event", {"calendar_id": "Home", "event_id": ev["id"][:8]}, "not found")
print("partial ids are not found")

fails("delete_event", {"calendar_id": "Home", "event_id": ev["id"]}, "whole_series")
deleted = ok("delete_event", {"calendar_id": "Home", "event_id": ev["id"], "whole_series": True})
assert deleted["scope"] == "series", deleted
deleted = ok("delete_event", {"calendar_id": "Home", "event_id": allday["event"]["id"]})
assert deleted["scope"] == "event", deleted
after = ok("list_events", {"start": "2026-11-16", "end": "2026-11-23"})
assert after["count"] == 0, after
print("deleted; list is empty again")

# --- Attendees and invitations (Radicale stores the lines; iCloud would also email) ---
invited = ok("create_event", {"calendar_id": "Home", "summary": "Planning", "start": "2026-11-24T10:00",
                              "attendees": [{"email": "Sam Smith <sam@example.com>"}, {"email": "alex@example.com", "optional": True}]})
ev3 = invited["event"]
assert ev3["organizer"]["email"] == "nikos@example.com", ev3
assert [a["email"] for a in ev3["attendees"]] == ["nikos@example.com", "sam@example.com", "alex@example.com"], ev3
assert ev3["attendees"][2]["optional"] is True and "my_response" not in ev3, ev3
ical3 = ok("get_event", {"calendar_id": "Home", "event_id": ev3["id"]})["ical"].replace("\r\n ", "")
assert "ORGANIZER" in ical3 and "RSVP=TRUE:mailto:sam@example.com" in ical3, ical3
print("created with attendees:", invited["message"])

changed = ok("update_event", {"calendar_id": "Home", "event_id": ev3["id"], "attendees": [{"email": "sam@example.com"}]})
assert [a["email"] for a in changed["event"]["attendees"]] == ["nikos@example.com", "sam@example.com"], changed
fails("create_event", {"calendar_id": "Home", "summary": "Bad", "start": "2026-11-24T10:00", "attendees": [{"email": "nope"}]}, "not a valid email")
print("attendee list replaced; bad address rejected")

# Someone else's invitation lands in our calendar (as iCloud's inbox processing would do).
invitation = ("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:e2e\r\nBEGIN:VEVENT\r\nUID:INVITE-1\r\nSUMMARY:Review\r\nSEQUENCE:2\r\n"
              "DTSTAMP:20261101T000000Z\r\nDTSTART;TZID=Europe/London:20261125T140000\r\nDTEND;TZID=Europe/London:20261125T150000\r\n"
              "RRULE:FREQ=WEEKLY;BYDAY=WE;COUNT=3\r\n"
              "ORGANIZER;CN=Boss:mailto:boss@example.com\r\n"
              "ATTENDEE;CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR:mailto:boss@example.com\r\n"
              "ATTENDEE;CN=Nikos;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:nikos@example.com\r\n"
              "END:VEVENT\r\nEND:VCALENDAR\r\n")
request = urllib.request.Request(f"{CALDAV_URL}/nikos/home/INVITE-1.ics", data=invitation.encode(), method="PUT",
                                 headers={"Content-Type": "text/calendar", "Authorization": "Basic " + base64.b64encode(b"nikos:secret").decode()})
with urllib.request.urlopen(request) as response:
    assert response.status in (201, 204), response.status
listed = ok("list_events", {"start": "2026-11-25", "end": "2026-11-26", "calendar_id": "Home"})
inv = next(e for e in listed["events"] if e["id"] == "INVITE-1")
assert inv["my_response"] == "NEEDS-ACTION" and inv["organizer"]["email"] == "boss@example.com", inv
fails("update_event", {"calendar_id": "Home", "event_id": "INVITE-1", "whole_series": True, "summary": "x"}, "respond_to_invitation")
one = ok("respond_to_invitation", {"calendar_id": "Home", "event_id": "INVITE-1", "response": "declined", "recurrence_id": "2026-12-02"})
assert one["scope"] == "occurrence" and one["event"]["my_response"] == "DECLINED", one
rest = ok("respond_to_invitation", {"calendar_id": "Home", "event_id": "INVITE-1", "response": "accepted"})
assert rest["scope"] == "series" and rest["event"]["my_response"] == "ACCEPTED", rest
ical_inv = ok("get_event", {"calendar_id": "Home", "event_id": "INVITE-1"})["ical"].replace("\r\n ", "")
assert ical_inv.count("SEQUENCE:2") == 2 and "RSVP=TRUE" not in ical_inv and "PARTSTAT=ACCEPTED:mailto:nikos@example.com" in ical_inv, ical_inv
print("invitation answered:", rest["message"])
fails("respond_to_invitation", {"calendar_id": "Home", "event_id": ev3["id"], "response": "accepted"}, "organised")
for uid in (ev3["id"], "INVITE-1"):
    ok("delete_event", {"calendar_id": "Home", "event_id": uid, "whole_series": uid == "INVITE-1"})

proc.stdin.close(); proc.wait(timeout=10)
print("E2E OK (server exit code", proc.returncode, ")")

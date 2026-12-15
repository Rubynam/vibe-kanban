"""Generate the Postman collection + environment for the remote server."""
import json
import sys
import uuid
from pathlib import Path

OUT = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).parent
OUT.mkdir(parents=True, exist_ok=True)


def ns(seed: str) -> str:
    return str(uuid.uuid5(uuid.NAMESPACE_URL, "vk-postman/" + seed))


def url(path: str, query=None):
    raw = "{{base_url}}/v1" + path
    parts = [p for p in path.strip("/").split("/") if p]
    u = {"raw": raw, "host": ["{{base_url}}"], "path": ["v1", *parts]}
    if query:
        u["query"] = [{"key": k, "value": v} for k, v in query.items()]
        u["raw"] += "?" + "&".join(f"{k}={v}" for k, v in query.items())
    return u


def strip_nulls(v):
    """Trường không đổi phải bỏ khỏi body update; gửi null là server trả 422."""
    if isinstance(v, dict):
        return {k: strip_nulls(x) for k, x in v.items() if x is not None}
    if isinstance(v, list):
        return [strip_nulls(x) for x in v]
    return v


def req(name, method, path, body=None, query=None, tests=None, pre=None,
        public=False, desc=None, status=None):
    """One request. `tests` is a list of JS lines run after the response."""
    status = status or 200
    exec_lines = [
        f"pm.test('{method} {path} -> {status}', () => pm.response.to.have.status({status}));",
    ]
    exec_lines += tests or []
    item = {
        "name": name,
        "event": [{"listen": "test", "script": {"type": "text/javascript", "exec": exec_lines}}],
        "request": {
            "method": method,
            "header": [],
            "url": url(path, query),
        },
    }
    if pre:
        item["event"].insert(0, {"listen": "prerequest",
                                 "script": {"type": "text/javascript", "exec": pre}})
    if body is not None and (method == "PATCH" or path.endswith("/bulk")):
        body = strip_nulls(body)
    if body is not None:
        item["request"]["header"].append({"key": "Content-Type", "value": "application/json"})
        item["request"]["body"] = {
            "mode": "raw",
            "raw": json.dumps(body, indent=2, ensure_ascii=False),
            "options": {"raw": {"language": "json"}},
        }
    if public:
        item["request"]["auth"] = {"type": "noauth"}
    if desc:
        item["request"]["description"] = desc
    return item


def folder(name, items, desc=None):
    f = {"name": name, "item": items}
    if desc:
        f["description"] = desc
    return f


def save(var, expr):
    return f"pm.collectionVariables.set('{var}', {expr});"


J = "const j = pm.response.json();"

# ---------------------------------------------------------------- auth
auth = folder("00 Auth", [
    req("Health", "GET", "/health", public=True, tests=[
        J, "pm.test('status ok', () => pm.expect(j.status).to.eql('ok'));"]),
    req("Auth methods", "GET", "/auth/methods", public=True, tests=[
        J, "pm.test('has oauth_providers', () => pm.expect(j.oauth_providers).to.be.an('array'));"]),
    req("1. OAuth web init (mở authorize_url trên trình duyệt)", "POST", "/oauth/web/init",
        public=True,
        body={"provider": "{{oauth_provider}}", "return_to": "{{oauth_return_to}}",
              "app_challenge": "{{app_challenge}}"},
        pre=[
            "// PKCE: verifier ngẫu nhiên, challenge = sha256 hex của verifier (giống handoff.rs).",
            "const chars = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789';",
            "let v = ''; for (let i = 0; i < 64; i++) v += chars[Math.floor(Math.random() * chars.length)];",
            "pm.collectionVariables.set('app_verifier', v);",
            "pm.collectionVariables.set('app_challenge', CryptoJS.SHA256(v).toString(CryptoJS.enc.Hex));",
        ],
        tests=[J, save("handoff_id", "j.handoff_id"), save("authorize_url", "j.authorize_url"),
               "console.log('Mở URL này trên trình duyệt, đăng nhập, rồi chép app_code từ URL chuyển về vào biến app_code:', j.authorize_url);"],
        desc="Sinh app_verifier/app_challenge rồi tạo handoff. Mở `authorize_url` (xem Console) "
             "trên trình duyệt; sau khi đăng nhập, server chuyển về `return_to?handoff_id=...&app_code=...`. "
             "Chép `app_code` vào biến collection `app_code` rồi chạy bước 2."),
    req("2. OAuth web redeem (lấy access_token)", "POST", "/oauth/web/redeem", public=True,
        body={"handoff_id": "{{handoff_id}}", "app_code": "{{app_code}}",
              "app_verifier": "{{app_verifier}}"},
        tests=[J, "pm.environment.set('access_token', j.access_token); pm.collectionVariables.set('access_token', j.access_token);", "pm.environment.set('refresh_token', j.refresh_token);", save("refresh_token", "j.refresh_token")]),
    req("Refresh token", "POST", "/tokens/refresh", public=True,
        body={"refresh_token": "{{refresh_token}}"},
        tests=[J, "pm.environment.set('access_token', j.access_token); pm.collectionVariables.set('access_token', j.access_token);",
               "if (j.refresh_token) { pm.environment.set('refresh_token', j.refresh_token); " + save("refresh_token", "j.refresh_token") + " }"]),
    req("Identity (lấy user_id)", "GET", "/identity", tests=[
        J, save("user_id", "j.user_id"),
        "pm.test('has user_id', () => pm.expect(j.user_id).to.be.a('string'));"]),
    req("Profile", "GET", "/profile"),
    req("Hosts", "GET", "/hosts"),
    req("Without token -> 401", "GET", "/identity", public=True, status=401,
        desc="Kiểm tra middleware require_session từ chối khi thiếu Bearer token."),
])

# ---------------------------------------------------------------- orgs
orgs = folder("01 Organizations & members", [
    req("Create organization", "POST", "/organizations",
        body={"name": "Postman Org {{run_suffix}}", "slug": "postman-{{run_suffix}}"},
        pre=["pm.collectionVariables.set('run_suffix', Date.now().toString(36));"],
        status=201, tests=[J, save("org_id", "j.organization.id")]),
    req("List organizations", "GET", "/organizations", tests=[
        J, "const o = (j.organizations || [])[0];",
        "if (o && !pm.collectionVariables.get('org_id')) " + save("org_id", "o.id")],
        desc="Nếu chưa có org_id (chưa chạy Create organization) thì lấy org đầu tiên."),
    req("Get organization", "GET", "/organizations/{{org_id}}"),
    req("Update organization", "PATCH", "/organizations/{{org_id}}",
        body={"name": "Postman Org (renamed)"}),
    req("List members", "GET", "/organizations/{{org_id}}/members", tests=[
        J, "const m = (j.members || [])[0];",
        "if (m && !pm.collectionVariables.get('user_id')) " + save("user_id", "m.user_id")],
        desc="Chưa chạy 00 Auth / Identity thì lấy user_id từ thành viên đầu tiên (org vừa tạo chỉ có bạn)."),
    req("Create invitation", "POST", "/organizations/{{org_id}}/invitations",
        body={"email": "{{invite_email}}", "role": "MEMBER"}, status=201,
        tests=[J, save("invitation_id", "j.invitation.id"),
               "if (j.invitation.token) " + save("invitation_token", "j.invitation.token")]),
    req("List invitations", "GET", "/organizations/{{org_id}}/invitations"),
    req("Get invitation by token (public)", "GET", "/invitations/{{invitation_token}}", public=True),
    req("Revoke invitation", "POST", "/organizations/{{org_id}}/invitations/revoke",
        body={"invitation_id": "{{invitation_id}}"}, status=204),
    req("Update member role", "PATCH", "/organizations/{{org_id}}/members/{{member_user_id}}/role",
        body={"role": "ADMIN"},
        desc="Cần một thành viên khác (member_user_id). Bỏ qua nếu org chỉ có mình bạn."),
    req("Remove member", "DELETE", "/organizations/{{org_id}}/members/{{member_user_id}}",
        status=204, desc="Cần một thành viên khác (member_user_id)."),
])

# ---------------------------------------------------------------- projects
projects = folder("02 Projects, statuses, tags", [
    req("Create project", "POST", "/projects",
        body={"organization_id": "{{org_id}}", "name": "Postman project", "color": "217 91% 60%"},
        tests=[J, save("project_id", "j.data.id"),
               "pm.test('has txid', () => pm.expect(j.txid).to.be.a('number'));"]),
    req("List projects", "GET", "/projects", query={"organization_id": "{{org_id}}"}),
    req("Get project", "GET", "/projects/{{project_id}}"),
    req("Update project", "PATCH", "/projects/{{project_id}}",
        body={"name": "Postman project (renamed)", "color": None, "sort_order": None}),
    req("Bulk update projects", "POST", "/projects/bulk",
        body={"updates": [{"id": "{{project_id}}", "name": None, "color": "160 84% 39%", "sort_order": 1}]}),

    req("Create project status", "POST", "/project_statuses",
        body={"project_id": "{{project_id}}", "name": "Todo (Postman)", "color": "220 9% 46%",
              "sort_order": 100, "hidden": False},
        tests=[J, save("status_id", "j.data.id")]),
    req("List project statuses", "GET", "/project_statuses", query={"project_id": "{{project_id}}"},
        tests=[J, "const s = j.project_statuses || [];",
               "const done = s.find(x => /done/i.test(x.name)); if (done) " + save("done_status_id", "done.id")]),
    req("Get project status", "GET", "/project_statuses/{{status_id}}"),
    req("Update project status", "PATCH", "/project_statuses/{{status_id}}",
        body={"name": "Todo (renamed)", "color": None, "sort_order": None, "hidden": None}),
    req("Bulk update project statuses", "POST", "/project_statuses/bulk",
        body={"updates": [{"id": "{{status_id}}", "name": None, "color": None, "sort_order": 101, "hidden": None}]}),

    req("Create tag", "POST", "/tags",
        body={"project_id": "{{project_id}}", "name": "postman", "color": "38 92% 50%"},
        tests=[J, save("tag_id", "j.data.id")]),
    req("List tags", "GET", "/tags", query={"project_id": "{{project_id}}"}),
    req("Get tag", "GET", "/tags/{{tag_id}}"),
    req("Update tag", "PATCH", "/tags/{{tag_id}}", body={"name": "postman-renamed", "color": None}),
])

# ---------------------------------------------------------------- issues
issue_body = {
    "project_id": "{{project_id}}", "status_id": "{{status_id}}", "title": "Postman issue A",
    "description": "Tạo từ Postman", "priority": "high", "start_date": None, "target_date": None,
    "completed_at": None, "sort_order": 1, "parent_issue_id": None,
    "parent_issue_sort_order": None, "extension_metadata": {},
}
issues = folder("03 Issues", [
    req("Create issue A", "POST", "/issues", body=issue_body,
        tests=[J, save("issue_id", "j.data.id")]),
    req("Create issue B", "POST", "/issues",
        body={**issue_body, "title": "Postman issue B", "priority": "low", "sort_order": 2},
        tests=[J, save("issue_b_id", "j.data.id")]),
    req("List issues", "GET", "/issues", query={"project_id": "{{project_id}}"}),
    req("Get issue", "GET", "/issues/{{issue_id}}"),
    req("Update issue", "PATCH", "/issues/{{issue_id}}",
        body={"title": "Postman issue A (edited)", "priority": "urgent"}),
    req("Search issues", "POST", "/issues/search",
        body={"project_id": "{{project_id}}", "search": "Postman", "sort_field": "priority",
              "sort_direction": "asc", "limit": 20, "offset": 0},
        tests=[J, "pm.test('found issues', () => pm.expect(j.total_count).to.be.at.least(1));"]),
    req("Bulk update issues", "POST", "/issues/bulk",
        body={"updates": [{"id": "{{issue_id}}", "sort_order": 10},
                          {"id": "{{issue_b_id}}", "sort_order": 11}]}),

    req("Create issue assignee", "POST", "/issue_assignees",
        body={"issue_id": "{{issue_id}}", "user_id": "{{user_id}}"},
        tests=[J, save("issue_assignee_id", "j.data.id")]),
    req("List issue assignees", "GET", "/issue_assignees", query={"issue_id": "{{issue_id}}"}),
    req("Get issue assignee", "GET", "/issue_assignees/{{issue_assignee_id}}"),

    req("Create issue follower", "POST", "/issue_followers",
        body={"issue_id": "{{issue_id}}", "user_id": "{{user_id}}"},
        tests=[J, save("issue_follower_id", "j.data.id")]),
    req("List issue followers", "GET", "/issue_followers", query={"issue_id": "{{issue_id}}"},
        tests=[J, "const f = (j.issue_followers || [])[0]; if (f) " + save("issue_follower_id", "f.id")],
        desc="Người tạo issue đã tự là follower, nên Create issue follower với chính mình trả 409."),
    req("Get issue follower", "GET", "/issue_followers/{{issue_follower_id}}"),

    req("Create issue tag", "POST", "/issue_tags",
        body={"issue_id": "{{issue_id}}", "tag_id": "{{tag_id}}"},
        tests=[J, save("issue_tag_id", "j.data.id")]),
    req("List issue tags", "GET", "/issue_tags", query={"issue_id": "{{issue_id}}"}),
    req("Get issue tag", "GET", "/issue_tags/{{issue_tag_id}}"),

    req("Create issue relationship (A blocking B)", "POST", "/issue_relationships",
        body={"issue_id": "{{issue_id}}", "related_issue_id": "{{issue_b_id}}",
              "relationship_type": "blocking"},
        tests=[J, save("issue_relationship_id", "j.data.id")]),
    req("List issue relationships", "GET", "/issue_relationships", query={"issue_id": "{{issue_id}}"}),
    req("Get issue relationship", "GET", "/issue_relationships/{{issue_relationship_id}}"),
])

# ---------------------------------------------------------------- comments
comments = folder("04 Comments & reactions", [
    req("Create comment", "POST", "/issue_comments",
        body={"issue_id": "{{issue_id}}", "message": "Comment từ Postman", "parent_id": None},
        tests=[J, save("comment_id", "j.data.id")]),
    req("Reply to comment", "POST", "/issue_comments",
        body={"issue_id": "{{issue_id}}", "message": "Reply", "parent_id": "{{comment_id}}"},
        tests=[J, save("reply_comment_id", "j.data.id")]),
    req("List comments", "GET", "/issue_comments", query={"issue_id": "{{issue_id}}"}),
    req("Get comment", "GET", "/issue_comments/{{comment_id}}"),
    req("Update comment", "PATCH", "/issue_comments/{{comment_id}}",
        body={"message": "Comment đã sửa", "parent_id": None}),
    req("Create reaction", "POST", "/issue_comment_reactions",
        body={"comment_id": "{{comment_id}}", "emoji": "👍"},
        tests=[J, save("reaction_id", "j.data.id")]),
    req("List reactions", "GET", "/issue_comment_reactions", query={"comment_id": "{{comment_id}}"}),
    req("Get reaction", "GET", "/issue_comment_reactions/{{reaction_id}}"),
    req("Update reaction", "PATCH", "/issue_comment_reactions/{{reaction_id}}", body={"emoji": "🎉"}),
])

# ---------------------------------------------------------------- workspaces + PRs
ws = folder("05 Workspaces & pull requests", [
    req("Create workspace", "POST", "/workspaces",
        body={"project_id": "{{project_id}}", "local_workspace_id": "{{local_workspace_id}}",
              "issue_id": "{{issue_id}}", "name": "postman-ws"},
        pre=["if (!pm.collectionVariables.get('local_workspace_id')) "
             "pm.collectionVariables.set('local_workspace_id', pm.variables.replaceIn('{{$guid}}'));"],
        tests=[J, save("workspace_id", "j.id")]),
    req("Workspace exists (HEAD)", "HEAD", "/workspaces/exists/{{local_workspace_id}}"),
    req("Get workspace by local id", "GET", "/workspaces/by-local-id/{{local_workspace_id}}"),
    req("Update workspace", "PATCH", "/workspaces",
        body={"local_workspace_id": "{{local_workspace_id}}", "name": "postman-ws-renamed",
              "files_changed": 3}),

    req("Create pull request", "POST", "/pull_requests",
        body={"url": "{{pr_url}}", "number": 1, "status": "open", "merged_at": None,
              "merge_commit_sha": None, "target_branch_name": "main", "issue_id": "{{issue_id}}",
              "local_workspace_id": None},
        tests=[J, save("pull_request_id", "j.data.id")]),
    req("List pull requests", "GET", "/pull_requests", query={"issue_id": "{{issue_id}}"}),
    req("Update pull request", "PATCH", "/pull_requests",
        body={"url": "{{pr_url}}", "status": "merged", "merged_at": "2026-01-01T00:00:00Z",
              "merge_commit_sha": "0000000000000000000000000000000000000000"}),
    req("Upsert pull request (by workspace)", "PUT", "/pull_requests",
        body={"url": "{{pr_url}}", "number": 1, "status": "open", "target_branch_name": "main",
              "local_workspace_id": "{{local_workspace_id}}"}),

    req("Link PR to issue B", "POST", "/pull_request_issues",
        body={"issue_id": "{{issue_b_id}}", "url": "{{pr_url}}", "number": 1, "status": "open",
              "merged_at": None, "merge_commit_sha": None, "target_branch_name": "main"},
        tests=[J, save("pull_request_issue_id", "j.data.id")]),
    req("List pull request issues", "GET", "/pull_request_issues", query={"issue_id": "{{issue_b_id}}"}),
    req("Get pull request issue", "GET", "/pull_request_issues/{{pull_request_issue_id}}"),
    req("Sync issue status from local merge", "POST",
        "/workspaces/{{local_workspace_id}}/sync_issue_status_from_local_merge", status=204,
        desc="Chuyển issue sang Done như khi merge cục bộ."),
])

# ---------------------------------------------------------------- attachments
attachments = folder("06 Attachments", [
    req("Init upload", "POST", "/attachments/init",
        body={"project_id": "{{project_id}}", "filename": "hello.txt", "size_bytes": 5,
              "hash": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"},
        tests=[J, save("upload_id", "j.upload_id"), save("upload_url", "j.upload_url")],
        desc="Cần cấu hình blob storage (Azure/R2). `hash` là sha256 của chuỗi `hello`. "
             "Sau đó PUT nội dung file lên `upload_url` rồi gọi Confirm."),
    req("Confirm upload", "POST", "/attachments/confirm",
        body={"project_id": "{{project_id}}", "upload_id": "{{upload_id}}", "filename": "hello.txt",
              "content_type": "text/plain", "size_bytes": 5,
              "hash": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"},
        tests=[J, "const a = j.attachment || j; if (a && a.id) " + save("attachment_id", "a.id")]),
    req("Commit issue attachments", "POST", "/issues/{{issue_id}}/attachments/commit",
        body={"attachment_ids": ["{{attachment_id}}"]}),
    req("List issue attachments", "GET", "/issues/{{issue_id}}/attachments"),
    req("Commit comment attachments", "POST", "/comments/{{comment_id}}/attachments/commit",
        body={"attachment_ids": ["{{attachment_id}}"]}),
    req("List comment attachments", "GET", "/comments/{{comment_id}}/attachments"),
    req("Attachment file URL", "GET", "/attachments/{{attachment_id}}/file"),
    req("Attachment thumbnail URL", "GET", "/attachments/{{attachment_id}}/thumbnail"),
    req("Delete attachment", "DELETE", "/attachments/{{attachment_id}}", status=204),
])

# ---------------------------------------------------------------- notifications / export / github / review
misc = folder("07 Notifications, export, GitHub app, review", [
    req("List notifications", "GET", "/notifications", query={"include_dismissed": "false"},
        tests=[J, "const n = (j.notifications || [])[0]; if (n) " + save("notification_id", "n.id")]),
    req("Get notification", "GET", "/notifications/{{notification_id}}"),
    req("Update notification", "PATCH", "/notifications/{{notification_id}}", body={"seen": True}),
    req("Bulk update notifications", "POST", "/notifications/bulk",
        body={"updates": [{"id": "{{notification_id}}", "seen": True}]}),
    req("Export (zip)", "POST", "/export",
        body={"organization_id": "{{org_id}}", "project_ids": [], "include_attachments": False},
        desc="Trả về file zip; trong Postman chọn Send and Download."),

    req("GitHub app install url", "GET", "/organizations/{{org_id}}/github-app/install-url"),
    req("GitHub app status", "GET", "/organizations/{{org_id}}/github-app/status"),
    req("GitHub app repositories", "GET", "/organizations/{{org_id}}/github-app/repositories"),
    req("Bulk set review-enabled", "PATCH",
        "/organizations/{{org_id}}/github-app/repositories/review-enabled",
        body={"enabled": True}),
    req("Uninstall GitHub app", "DELETE", "/organizations/{{org_id}}/github-app", status=204),

    req("Review init (public)", "POST", "/review/init", public=True,
        body={"gh_pr_url": "{{pr_url}}", "email": "{{invite_email}}", "pr_title": "Postman review"},
        tests=[J, save("review_id", "j.review_id")]),
    req("Review status (public)", "GET", "/review/{{review_id}}/status", public=True),
    req("Review (public)", "GET", "/review/{{review_id}}", public=True),
    req("Review metadata (public)", "GET", "/review/{{review_id}}/metadata", public=True),
])

# ---------------------------------------------------------------- cleanup
cleanup = folder("99 Cleanup", [
    req("Delete reaction", "DELETE", "/issue_comment_reactions/{{reaction_id}}"),
    req("Delete reply comment", "DELETE", "/issue_comments/{{reply_comment_id}}"),
    req("Delete comment", "DELETE", "/issue_comments/{{comment_id}}"),
    req("Delete pull request issue", "DELETE", "/pull_request_issues/{{pull_request_issue_id}}"),
    req("Delete issue relationship", "DELETE", "/issue_relationships/{{issue_relationship_id}}"),
    req("Delete issue tag", "DELETE", "/issue_tags/{{issue_tag_id}}"),
    req("Delete issue follower", "DELETE", "/issue_followers/{{issue_follower_id}}"),
    req("Delete issue assignee", "DELETE", "/issue_assignees/{{issue_assignee_id}}"),
    req("Delete workspace", "DELETE", "/workspaces",
        body={"local_workspace_id": "{{local_workspace_id}}"}, status=204,
        tests=[save("local_workspace_id", "''")]),
    req("Delete issue B", "DELETE", "/issues/{{issue_b_id}}"),
    req("Delete issue A", "DELETE", "/issues/{{issue_id}}"),
    req("Delete tag", "DELETE", "/tags/{{tag_id}}"),
    req("Delete project status", "DELETE", "/project_statuses/{{status_id}}"),
    req("Delete project", "DELETE", "/projects/{{project_id}}"),
    req("Delete organization", "DELETE", "/organizations/{{org_id}}", status=204),
    req("Logout", "POST", "/oauth/logout", status=204,
        desc="Huỷ session; access_token hiện tại sẽ không dùng được nữa."),
])

variables = {
    "oauth_provider": "github",
    "oauth_return_to": "{{base_url}}/",
    "app_verifier": "", "app_challenge": "", "handoff_id": "", "authorize_url": "",
    "app_code": "", "refresh_token": "", "user_id": "", "run_suffix": "",
    "org_id": "", "invitation_id": "", "invitation_token": "", "member_user_id": "",
    "invite_email": "postman-invitee@example.com",
    "project_id": "", "status_id": "", "done_status_id": "", "tag_id": "",
    "issue_id": "", "issue_b_id": "", "issue_assignee_id": "", "issue_follower_id": "",
    "issue_tag_id": "", "issue_relationship_id": "", "comment_id": "", "reply_comment_id": "",
    "reaction_id": "", "workspace_id": "", "local_workspace_id": "",
    "pr_url": "https://github.com/example/repo/pull/1", "pull_request_id": "",
    "pull_request_issue_id": "", "upload_id": "", "upload_url": "", "attachment_id": "",
    "notification_id": "", "review_id": "",
}

# Variables each request saves, so the check below can say where one comes from.
producers = {}
SET_RE = __import__("re").compile(r"collectionVariables\.set\('(\w+)'")
for f in [auth, orgs, projects, issues, comments, ws, attachments, misc, cleanup]:
    for it in f["item"]:
        for ev in it["event"]:
            if ev["listen"] != "test":
                continue
            for line in ev["script"]["exec"]:
                for var in SET_RE.findall(line):
                    producers.setdefault(var, f"{f['name']} / {it['name']}")
producers["org_id"] = "01 Organizations & members / Create organization (hoặc List organizations để lấy org có sẵn)"
producers["app_code"] = "chạy get-token.py, hoặc chép app_code từ thanh địa chỉ sau khi đăng nhập"
producers["access_token"] = "chạy get-token.py rồi import file environment nó tạo"
producers["member_user_id"] = "điền tay user_id của một thành viên khác trong org"

# Set by the request's own pre-request script, which runs after this check.
SELF_SET = ["app_challenge", "app_verifier", "run_suffix", "local_workspace_id"]

check_missing = [
    "// Không gửi request khi một {{biến}} còn trống: báo request nào tạo ra nó.",
    "const producers = " + json.dumps(producers, ensure_ascii=False) + ";",
    "const selfSet = " + json.dumps(SELF_SET) + ";",
    "const text = [pm.request.url.toString(), pm.request.body && pm.request.body.raw || '',",
    "  // Request không ghi auth riêng thì dùng Bearer của collection.",
    "  (pm.request.auth && pm.request.auth.type) === 'noauth' ? '' : '{{access_token}}'].join(' ');",
    "const names = [...new Set([...text.matchAll(/\\{\\{([A-Za-z_]+)\\}\\}/g)].map(m => m[1]))];",
    "const missing = names.filter(n => !selfSet.includes(n) && !pm.variables.get(n));",
    "if (missing.length) {",
    "  throw new Error('Thiếu biến: ' + missing.map(n => n + ' -> ' + (producers[n] || 'chạy request tạo ra nó trước')).join('; '));",
    "}",
]

# Server cho access_token sống 120 s và xoay vòng refresh_token (dùng lại token cũ là
# mất phiên). Trước mỗi request cần đăng nhập: token sắp hết hạn thì đổi token mới.
auto_refresh = [
    "// Tự làm mới access_token khi còn dưới 20 s (server cho sống 120 s).",
    "const needsToken = (pm.request.auth && pm.request.auth.type) !== 'noauth';",
    "const refreshToken = pm.environment.get('refresh_token') || pm.collectionVariables.get('refresh_token');",
    "const accessToken = pm.environment.get('access_token') || pm.collectionVariables.get('access_token');",
    "const expOf = (t) => {",
    "  try {",
    "    const p = t.split('.')[1].replace(/-/g, '+').replace(/_/g, '/');",
    "    return JSON.parse(atob(p + '='.repeat((4 - p.length % 4) % 4))).exp || 0;",
    "  } catch (e) { return 0; }",
    "};",
    "if (needsToken && refreshToken && (!accessToken || expOf(accessToken) - Date.now() / 1000 < 20)) {",
    "  pm.sendRequest({",
    "    url: pm.variables.replaceIn('{{base_url}}') + '/v1/tokens/refresh',",
    "    method: 'POST',",
    "    header: { 'Content-Type': 'application/json' },",
    "    body: { mode: 'raw', raw: JSON.stringify({ refresh_token: refreshToken }) },",
    "  }, (err, res) => {",
    "    if (err || res.code !== 200) { console.warn('Làm mới token lỗi: ' + (err || res.code + ' ' + res.text())); return; }",
    "    const j = res.json();",
    "    pm.environment.set('access_token', j.access_token);",
    "    pm.collectionVariables.set('access_token', j.access_token);",
    "    pm.environment.set('refresh_token', j.refresh_token);",
    "    pm.collectionVariables.set('refresh_token', j.refresh_token);",
    "  });",
    "}",
]

collection = {
    "event": [
        {"listen": "prerequest", "script": {"type": "text/javascript", "exec": auto_refresh + [""] + check_missing}},
    ],
    "info": {
        "_postman_id": ns("collection"),
        "name": "Vibe Kanban – Remote server",
        "description": (
            "Bộ request kiểm thử `crates/remote` (remote-server). Mọi route nằm dưới `/v1`.\n\n"
            "1. Chọn environment *Remote server – local* (base_url mặc định http://localhost:3100).\n"
            "2. Lấy token (đăng nhập GitHub): Postman không tự đăng nhập GitHub được vì server dùng "
            "luồng handoff riêng, không phải OAuth2 chuẩn. Cách nhanh: chạy "
            "`python3 integration-test/postman/get-token.py`, đăng nhập trên trình duyệt vừa mở, rồi "
            "import file `remote-server-token.postman_environment.json` nó tạo ra. Cách thủ công: chạy "
            "`00 Auth / 1. OAuth web init`, mở `authorize_url`, đăng nhập, chép `app_code` trên thanh "
            "địa chỉ vào biến collection `app_code`, chạy `2. OAuth web redeem`.\n"
            "3. Chạy các folder 01 → 05 theo thứ tự (Collection Runner hoặc newman); mỗi request "
            "tự lưu id cho request sau. 06/07 cần blob storage, GitHub app, review worker nên có "
            "thể lỗi trên stack local. 99 dọn dữ liệu đã tạo."
        ),
        "schema": "https://schema.getpostman.com/json/collection/v2.1.0/collection.json",
    },
    "auth": {"type": "bearer", "bearer": [{"key": "token", "value": "{{access_token}}", "type": "string"}]},
    "item": [auth, orgs, projects, issues, comments, ws, attachments, misc, cleanup],
    "variable": [{"key": k, "value": v} for k, v in variables.items()],
}

environment = {
    "id": ns("env-local"),
    "name": "Remote server – local",
    "values": [
        {"key": "base_url", "value": "http://localhost:3100", "type": "default", "enabled": True},
        {"key": "access_token", "value": "", "type": "secret", "enabled": True},
    ],
    "_postman_variable_scope": "environment",
}

(OUT / "remote-server.postman_collection.json").write_text(
    json.dumps(collection, indent=2, ensure_ascii=False) + "\n")
(OUT / "remote-server-local.postman_environment.json").write_text(
    json.dumps(environment, indent=2, ensure_ascii=False) + "\n")
count = sum(len(f["item"]) for f in collection["item"])
print(f"wrote {count} requests to {OUT}")

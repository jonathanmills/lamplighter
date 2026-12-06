# Signing in to the Lamplighter web UI with Keycloak (OIDC)

This guide switches the Lamplighter web UI from LDAP password sign-in to single sign-on through Keycloak, using OpenID Connect (OIDC).

When you're done:

- People sign in through Keycloak. The web UI never sees their password.
- The LDAP password form is turned off.
- LDAP still tells the web UI who each person is and which groups they're in, and those groups decide what each person can do.

## How it fits together

1. A person clicks **Sign in with single sign-on** and signs in on Keycloak's page.
2. Keycloak sends the web UI a token. The web UI reads one value from it, `preferred_username`.
3. The web UI looks up that value in LDAP and finds the person's account and groups.
4. The groups are mapped to roles in the web UI.

Keycloak decides *whether* someone can sign in. LDAP decides *who they are* and *what they can do*.

## Before you begin

You need:

- The Lamplighter web UI installed and running at its final address, with its `ldap:` section already working.
- A Keycloak realm whose users are the same people as in your LDAP directory, and an account that can manage clients in that realm.
- The web UI host must be able to reach Keycloak over HTTPS, and so must people's browsers.
- Root access on the web UI host.

This guide uses these example names. Replace them with your own.

| What | Example |
|---|---|
| Web UI address | `https://lamplighter.example.com` |
| Keycloak issuer (address + realm) | `https://auth.example.com/realms/example` |
| LDAP server | `ldaps://ldap.example.com` |
| LDAP users | `ou=People,dc=example,dc=com` |
| LDAP groups | `ou=Groups,dc=example,dc=com` |
| A user | LDAP uid `jdoe`, Keycloak username `jane.doe@example.com` |

## Step 1: Create the Keycloak client

In the Keycloak admin console, in your realm, go to **Clients** › **Create client**.

The web UI uses one sign-in method: the browser is sent to Keycloak's login page, and the web UI then exchanges the result for a token using its client secret and PKCE. Turn on only what that needs and nothing else. Every extra grant or endpoint is another way to get tokens for this client that the web UI never uses.

### Set these

| Setting | Value |
|---|---|
| Client type | OpenID Connect |
| Client ID | `lamplighter-webui` |
| Name | Lamplighter |
| Root URL | `https://lamplighter.example.com` |
| Home URL | `https://lamplighter.example.com` |
| Valid redirect URIs | `https://lamplighter.example.com/auth/callback` (this exact address, no `*` wildcard) |
| Valid post logout redirect URIs | `https://lamplighter.example.com/auth/login` |
| Web origins | `https://lamplighter.example.com` |
| Client authentication | **On** (makes this a confidential client with a secret) |
| Standard flow | **On** (the browser sign-in) |
| Require PKCE | **On** |
| PKCE method | `S256` |

### Turn these off

| Setting | Why it's off |
|---|---|
| Direct access grants | Would let anything holding the client secret trade a username and password straight for tokens, skipping Keycloak's login page and any second factor. |
| Implicit flow | An outdated flow that puts tokens in the browser's address bar. |
| Service account roles | Would let the client secret alone, with no user, obtain tokens. |
| Standard Token Exchange, JWT Authorization Grant, OAuth 2.0 Device Authorization Grant, OIDC CIBA Grant | Other ways of getting tokens. The web UI uses none of them. |
| Authorization | Keycloak's own fine-grained permissions. The web UI's permissions come from LDAP groups instead. |
| Require DPoP bound tokens | The web UI doesn't use DPoP, so sign-in would fail with this on. |
| Front channel logout | The web UI has no logout endpoint for Keycloak to call. Signing out already goes through Keycloak (see Step 7). |
| Consent required | People sign in to their own organization's tool, so there's nothing to ask them. |

### Leave these empty or alone

| Setting | Why |
|---|---|
| Admin URL, Backchannel logout URL, Front-channel logout URL | Empty. The web UI has no endpoints for Keycloak to call. |
| **Roles** tab (client roles) | Not used. Roles come from LDAP groups. |
| Mappers, and the **Client scopes** › **Setup** list | Leave as created. The built-in `profile` scope already sends `preferred_username`, which is all the web UI reads. No group, role or audience mapper is needed. |
| **Keys** tab | Leave as created. The client signs in to Keycloak with its client ID and secret. |
| Login theme | Your choice. It doesn't affect the web UI. |

Save. Then open the **Credentials** tab and copy the **Client secret**. You'll need it in Step 4.

## Step 2: See what username Keycloak sends

The web UI looks up `preferred_username` in LDAP, so check what that value looks like for your users.

1. In the `lamplighter-webui` client, open the **Client scopes** tab, then the **Evaluate** sub-tab.
2. In **Users**, pick a user you know.
3. On the right, click **Generated ID token**.

Find the `preferred_username` line:

```json
"preferred_username": "jane.doe@example.com",
```

- **If it's the same as the person's LDAP uid**, skip to Step 4.
- **If it's something else**, as here (an email address, while the LDAP uid is `jdoe`), do Step 3.

## Step 3: Let LDAP find users by that username

Find the LDAP attribute that holds the same value as `preferred_username`. On the web UI host, search one user's entry for it:

```
ldapsearch -x -H ldaps://ldap.example.com -b ou=People,dc=example,dc=com "(uid=jdoe)" | grep -i 'jane.doe@example.com'
```

The output names the attribute:

```
mailRoutingAddress: jane.doe@example.com
```

Tell the web UI to match users on either their uid or that attribute. In `/etc/lamplighter.d/webui/config.yaml`, add a `filter` line under `ldap:` › `users:`, using your attribute in place of `mailRoutingAddress`:

```yaml
ldap:
  users:
    base_dn: ou=People,dc=example,dc=com
    filter: "(&(objectClass=posixAccount)(|(uid={username})(mailRoutingAddress={username})))"
```

The person's identity in the web UI stays their uid (`jdoe`).

Check that both names now find the same account:

```
/opt/lamplighter-webui/bin/python - <<'EOF'
from lamplighter_webui.config import load_settings
from lamplighter_webui.ldapdir import Directory
d = Directory(load_settings("/etc/lamplighter.d/webui/config.yaml").ldap)
for name in ("jdoe", "jane.doe@example.com"):
    u = d.find_user(name, refresh=True)
    print(f"{name:24} ->", (u.uid, len(u.groups), "groups") if u else "NOT FOUND")
EOF
```

Both lines should show the same uid and the same number of groups:

```
jdoe                     -> ('jdoe', 12, 'groups')
jane.doe@example.com     -> ('jdoe', 12, 'groups')
```

## Step 4: Store the client secret

The client secret is a password for the web UI itself. Together with the client ID, it's what Keycloak checks before handing out tokens for this client. It goes in a file of its own, never in `config.yaml`, with these exact permissions:

| | Value | Why |
|---|---|---|
| Owner | `root` | Only root can change it. |
| Group | `lamplighter-webui` | The web UI service runs as this user and must be able to read the file. |
| Mode | `0640` | Owner can read and write, the group can only read, everyone else has no access. |

Create the empty file with those permissions first, then add the secret. That way the secret never exists in a file anyone else can read, even for a moment:

```
install -m 0640 -o root -g lamplighter-webui /dev/null /etc/lamplighter.d/webui/oidc-client.secret
vi /etc/lamplighter.d/webui/oidc-client.secret
```

Paste the client secret from Step 1 on a single line and save. An editor keeps the secret out of your shell history, which a command like `echo SECRET > file` would not.

Check the permissions:

```
ls -l /etc/lamplighter.d/webui/oidc-client.secret
```

```
-rw-r----- 1 root lamplighter-webui 33 ... /etc/lamplighter.d/webui/oidc-client.secret
```

Then check that the service account can actually read it:

```
runuser -u lamplighter-webui -- test -r /etc/lamplighter.d/webui/oidc-client.secret && echo readable
```

You should see `readable`. The web UI reads this file when it starts, so it won't start unless the service account can read it.

## Step 5: Configure the web UI

Edit `/etc/lamplighter.d/webui/config.yaml`.

**Turn on OIDC:**

```yaml
oidc:
  enabled: true
  issuer: https://auth.example.com/realms/example
  client_id: lamplighter-webui
  client_secret_file: /etc/lamplighter.d/webui/oidc-client.secret
  username_claim: preferred_username
```

If Keycloak's certificate is signed by a private CA rather than a public one, also add `ca_file:` with the path to that CA certificate.

**Turn off the LDAP password form:**

```yaml
login:
  ldap_bind_enabled: false
```

**Map LDAP groups to roles:**

```yaml
access:
  bootstrap_admin_groups:
    - cn=lamplighter-admins,ou=Groups,dc=example,dc=com
  role_mappings:
    - group: cn=lamplighter-datamgr,ou=Groups,dc=example,dc=com
      roles: [data-manager]
    - group: cn=lamplighter-viewers,ou=Groups,dc=example,dc=com
      roles: [viewer]
```

The roles are:

| Role | Can |
|---|---|
| `user` | See the dashboard and their own paths |
| `viewer` | Also see aggregate usage |
| `data-manager` | Also see every user's usage and paths, find and export cold data, and manage reports |
| `admin` | Everything |

How the mappings apply:

- Members of a `bootstrap_admin_groups` group are always admins.
- Someone in several mapped groups gets every role those groups grant.
- Someone in none of them is refused at sign-in.
- Group names must be full DNs, exactly as they appear in LDAP.

## Step 6: Check before restarting

```
/opt/lamplighter-webui/bin/python - <<'EOF'
from lamplighter_webui.config import load_settings
s = load_settings("/etc/lamplighter.d/webui/config.yaml")
print("callback :", s.server.base_url.rstrip("/") + "/auth/callback")
print("issuer   :", s.oidc.issuer)
print("password form enabled:", s.login.ldap_bind_enabled)
EOF
curl -sS https://auth.example.com/realms/example/.well-known/openid-configuration \
  | python3 -c 'import json,sys; print("keycloak :", json.load(sys.stdin)["issuer"])'
```

Check three things:

- `callback` is exactly the **Valid redirect URI** from Step 1.
- `issuer` and `keycloak` are exactly the same.
- `password form enabled` is `False`.

## Step 7: Restart and sign in

```
systemctl restart lamplighter-webui.service
systemctl is-active lamplighter-webui.service
```

You should see `active`.

Open `https://lamplighter.example.com` in a private browser window. The sign-in page now offers only **Sign in with single sign-on**. Click it, sign in on Keycloak's page, and you'll come back to the web UI's Overview.

To confirm who the web UI thinks you are, open `https://lamplighter.example.com/api/me` in the same window:

```json
{
  "uid": "jdoe",
  "roles": ["admin"],
  "login_method": "oidc",
  ...
}
```

You should see your LDAP uid (not the Keycloak username), the roles your groups grant, and `"login_method": "oidc"`.

Signing out ends the Keycloak session as well and returns you to the sign-in page.

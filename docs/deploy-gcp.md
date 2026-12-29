# Deploying BRouter Rust on Google Cloud (`brouter.courses`)

Low-cost, serverless production setup using:

- **Firebase Hosting** — Global CDN + automatic HTTPS for `brouter.courses`, serving the Leptos WASM Web UI (`crates/brouter-ui/dist`) with zero cold start and proxying `/brouter`, `/brouter/**`, `/api/**`, and `/mcp` to Cloud Run.
- **Cloud Run** (`brouter-api`, `europe-west1`) — Scales to zero when idle; serves the routing HTTP API and stateless Streamable HTTP MCP (`--mcp-stateless`) protected by a Bearer token from **GCP Secret Manager**. (`--export-dir` is omitted on Cloud Run so `export_route_gpx` refuses writes to ephemeral container disk.)
- **Cloud Storage (GCS)** — Holds the ~3 GB of European 5°×5° `.rd5` tiles, mounted read-only into Cloud Run via GCS FUSE (`~$0.05/mo`).
- **Cloud Storage (GCS), second bucket** — Holds uploaded custom profiles, mounted read-write and shared by all Cloud Run instances. Profiles are deleted 180 days after their last upload.
- **Cloud Run Job** (`brouter-sync-segments`) — Downloads & CRC32-verifies `.rd5` tiles from `brouter.de` straight into the GCS bucket (on demand or weekly via Cloud Scheduler).
- **GitHub Actions** ([`.github/workflows/deploy.yml`](../.github/workflows/deploy.yml)) — Keyless auto-deployment via Workload Identity Federation on `v*` release tags (plus manual `workflow_dispatch`).

Expected monthly cost at low-to-moderate traffic: **~$0.50 – $2/mo** (most usage stays inside the Cloud Run + Firebase Hosting free tiers; Secret Manager is ~$0.06/mo for 1 active secret version).

---

## 1. One-Time GCP Bootstrap

Run these commands once in a terminal with `gcloud` authenticated (`gcloud auth login`), or directly in **Google Cloud Shell**.

```bash
# --- Configure these values ---
export PROJECT_ID="brouter-courses"              # must be globally unique in GCP
export REGION="europe-west1"                     # Belgium (Tier-1 pricing; matches firebase.json)
export BUCKET="${PROJECT_ID}-segments"           # globally unique GCS bucket name
export PROFILES_BUCKET="${PROJECT_ID}-custom-profiles" # globally unique GCS bucket name
export GITHUB_REPO="jb381/brouter-rust"          # owner/repo allowed to deploy

# 1) Create (or select) your GCP project & link your billing account (with credits)
gcloud projects create "$PROJECT_ID" --name="BRouter Courses" || true
gcloud config set project "$PROJECT_ID"

# List your billing accounts and link the one holding your GCP credits:
gcloud billing accounts list
# Replace BILLING_ACCOUNT_ID with the ACCOUNT_ID from above:
# gcloud billing projects link "$PROJECT_ID" --billing-account="BILLING_ACCOUNT_ID"

# 2) Enable required GCP APIs
gcloud services enable \
  run.googleapis.com \
  artifactregistry.googleapis.com \
  storage.googleapis.com \
  secretmanager.googleapis.com \
  iam.googleapis.com \
  iamcredentials.googleapis.com \
  cloudresourcemanager.googleapis.com \
  firebase.googleapis.com \
  firebasehosting.googleapis.com \
  cloudscheduler.googleapis.com

export PROJECT_NUMBER="$(gcloud projects describe "$PROJECT_ID" --format='value(projectNumber)')"

# 3) Create Artifact Registry repository (with cleanup policy to keep only last 3 images)
gcloud artifacts repositories create brouter \
  --repository-format=docker \
  --location="$REGION" \
  --description="BRouter Rust Cloud Run images"

cat > /tmp/ar-cleanup.json <<'EOF'
[
  {
    "name": "keep-recent-3",
    "action": {"type": "KEEP"},
    "mostRecentVersions": {"keepCount": 3}
  },
  {
    "name": "delete-old",
    "action": {"type": "DELETE"},
    "condition": {"tagState": "ANY", "olderThan": "86400s"}
  }
]
EOF

gcloud artifacts repositories set-cleanup-policies brouter \
  --location="$REGION" \
  --policy=/tmp/ar-cleanup.json
rm -f /tmp/ar-cleanup.json

# 4) Create GCS bucket for Europe .rd5 segments (same region as Cloud Run = $0 internal transfer)
gcloud storage buckets create "gs://${BUCKET}" \
  --location="$REGION" \
  --uniform-bucket-level-access \
  --public-access-prevention

# Second bucket for uploaded custom profiles, which expire 180 days after their last upload
gcloud storage buckets create "gs://${PROFILES_BUCKET}" \
  --location="$REGION" \
  --uniform-bucket-level-access \
  --public-access-prevention

cat > /tmp/profiles-lifecycle.json <<'EOF'
{"rule": [{"action": {"type": "Delete"}, "condition": {"age": 180}}]}
EOF
gcloud storage buckets update "gs://${PROFILES_BUCKET}" \
  --lifecycle-file=/tmp/profiles-lifecycle.json
rm -f /tmp/profiles-lifecycle.json

# 5) Create dedicated Service Accounts (least privilege)
gcloud iam service-accounts create brouter-runtime \
  --display-name="BRouter Cloud Run Runtime & Sync Job"

gcloud iam service-accounts create brouter-deploy \
  --display-name="BRouter GitHub Actions Deployer"

export RUNTIME_SA="brouter-runtime@${PROJECT_ID}.iam.gserviceaccount.com"
export DEPLOY_SA="brouter-deploy@${PROJECT_ID}.iam.gserviceaccount.com"

# Grant runtime SA read/write access ONLY to the two buckets
for bucket in "$BUCKET" "$PROFILES_BUCKET"; do
  gcloud storage buckets add-iam-policy-binding "gs://${bucket}" \
    --member="serviceAccount:${RUNTIME_SA}" \
    --role="roles/storage.objectUser"
done

# Create the Bearer token secret for https://brouter.courses/mcp
export MCP_TOKEN="$(openssl rand -hex 32)"
printf '%s' "$MCP_TOKEN" | gcloud secrets create brouter-mcp-token \
  --replication-policy="user-managed" \
  --locations="$REGION" \
  --data-file=-

# Runtime SA reads the token value; deploy SA only gets metadata view for deploy checks
gcloud secrets add-iam-policy-binding brouter-mcp-token \
  --member="serviceAccount:${RUNTIME_SA}" \
  --role="roles/secretmanager.secretAccessor"

gcloud secrets add-iam-policy-binding brouter-mcp-token \
  --member="serviceAccount:${DEPLOY_SA}" \
  --role="roles/secretmanager.viewer"

# Grant deploy SA permission to push images, deploy Cloud Run, and deploy Firebase Hosting
for role in \
  roles/artifactregistry.writer \
  roles/run.admin \
  roles/firebasehosting.admin \
  roles/serviceusage.serviceUsageConsumer; do
  gcloud projects add-iam-policy-binding "$PROJECT_ID" \
    --member="serviceAccount:${DEPLOY_SA}" \
    --role="$role"
done

# Allow deploy SA to attach RUNTIME_SA to Cloud Run services & jobs
gcloud iam service-accounts add-iam-policy-binding "$RUNTIME_SA" \
  --member="serviceAccount:${DEPLOY_SA}" \
  --role="roles/iam.serviceAccountUser"

# 6) Configure keyless GitHub Actions Workload Identity Federation (no JSON keys!)
gcloud iam workload-identity-pools create github-pool \
  --location="global" \
  --display-name="GitHub Actions Pool"

gcloud iam workload-identity-pools providers create-oidc github-provider \
  --location="global" \
  --workload-identity-pool="github-pool" \
  --display-name="GitHub OIDC Provider" \
  --issuer-uri="https://token.actions.githubusercontent.com" \
  --attribute-mapping="google.subject=assertion.sub,attribute.repository=assertion.repository,attribute.ref=assertion.ref" \
  --attribute-condition="assertion.repository=='${GITHUB_REPO}' && (assertion.ref=='refs/heads/main' || assertion.ref.startsWith('refs/tags/v'))"

gcloud iam service-accounts add-iam-policy-binding "$DEPLOY_SA" \
  --role="roles/iam.workloadIdentityUser" \
  --member="principalSet://iam.googleapis.com/projects/${PROJECT_NUMBER}/locations/global/workloadIdentityPools/github-pool/attribute.repository/${GITHUB_REPO}"

# 7) Print the exact values to paste into GitHub Repository Variables + your MCP Bearer token
echo ""
echo "=== Paste into GitHub: Settings -> Secrets and variables -> Actions -> Variables ==="
echo "GCP_PROJECT_ID       = ${PROJECT_ID}"
echo "GCP_REGION           = ${REGION}"
echo "GCP_WIF_PROVIDER     = projects/${PROJECT_NUMBER}/locations/global/workloadIdentityPools/github-pool/providers/github-provider"
echo "GCP_DEPLOY_SA        = ${DEPLOY_SA}"
echo "GCP_RUNTIME_SA       = ${RUNTIME_SA}"
echo "GCS_SEGMENTS_BUCKET  = ${BUCKET}"
echo "GCS_PROFILES_BUCKET  = ${PROFILES_BUCKET}"
echo ""
echo "=== Save your MCP Bearer token (for https://brouter.courses/mcp) ==="
echo "BROUTER_MCP_TOKEN    = ${MCP_TOKEN}"
```

> **Upgrading from an older `main`-only WIF condition:** If you bootstrapped GCP before tag-based deployments were enabled, run this once so GitHub Actions can authenticate when deploying `v*` release tags:
>
> ```bash
> gcloud iam workload-identity-pools providers update-oidc github-provider \
>   --project="$PROJECT_ID" \
>   --location="global" \
>   --workload-identity-pool="github-pool" \
>   --attribute-condition="assertion.repository=='jb381/brouter-rust' && (assertion.ref=='refs/heads/main' || assertion.ref.startsWith('refs/tags/v'))"
> ```

> **Upgrading from a setup without a profiles bucket:** Uploaded profiles used to live on a single Cloud Run instance. To keep them, set `PROJECT_ID`, `REGION`, `PROFILES_BUCKET` and `RUNTIME_SA` as above, then create the bucket, its lifecycle rule and its IAM binding with the commands from steps 4 and 5. Add the bucket name as the GitHub variable `GCS_PROFILES_BUCKET`; the next deploy mounts it. Without the variable, deploys keep working as before.

---

## 2. Enable Firebase Hosting on the Project

Either via CLI:

```bash
npx --yes firebase-tools@13 login
npx --yes firebase-tools@13 projects:addfirebase "$PROJECT_ID"
```

Or in the browser: open [Firebase Console](https://console.firebase.google.com/) → **Add project** → select your existing `$PROJECT_ID` GCP project (takes ~20 seconds, stays on the exact same GCP billing account/credits).

---

## 3. Add GitHub Repository Variables

In GitHub, open **Settings → Secrets and variables → Actions → Variables** and add the 7 values printed at the end of Step 1:

| Variable | Example |
|---|---|
| `GCP_PROJECT_ID` | `brouter-courses` |
| `GCP_REGION` | `europe-west1` |
| `GCP_WIF_PROVIDER` | `projects/123456789/locations/global/workloadIdentityPools/github-pool/providers/github-provider` |
| `GCP_DEPLOY_SA` | `brouter-deploy@brouter-courses.iam.gserviceaccount.com` |
| `GCP_RUNTIME_SA` | `brouter-runtime@brouter-courses.iam.gserviceaccount.com` |
| `GCS_SEGMENTS_BUCKET` | `brouter-courses-segments` |
| `GCS_PROFILES_BUCKET` | `brouter-courses-custom-profiles` |

*(No GitHub secrets are needed — Workload Identity Federation uses short-lived OIDC tokens, and the MCP Bearer token lives directly in GCP Secret Manager.)*

---

## 4. First Deploy, Releasing New Versions & Populate Europe `.rd5` Tiles

1. Cut and push a version tag (e.g. `./scripts/release.sh 0.9.0 && git push origin main --follow-tags`), or manually run **Actions → Deploy (GCP Cloud Run + Firebase Hosting) → Run workflow** for the initial bootstrap.
   - Pushing a `v*` tag triggers both [`.github/workflows/release.yml`](../.github/workflows/release.yml) (GitHub Release + binaries) and [`.github/workflows/deploy.yml`](../.github/workflows/deploy.yml) (production deploy).
   - `deploy-backend` deploys `brouter-api` first (with `BROUTER_MCP_TOKEN` wired from Secret Manager, `--mcp-stateless` enabled, and release version metadata baked in), then `deploy-frontend` publishes the WASM UI & `/brouter`, `/api/**`, `/mcp` rewrites to Firebase Hosting.
   - Verify the deployed version at `https://brouter.courses/api/version` and in the Web UI sidebar footer.
2. In the **Run workflow** dialog, check **`trigger_segment_sync = true`** and pick:
   - `dach` (4 tiles, ~730 MB, ~30 s) for a quick smoke test, or
   - `europe` (~60 land tiles, ~3 GB, a few minutes inside Cloud Run Job).

Or run the sync job directly from your terminal:

```bash
gcloud run jobs execute brouter-sync-segments \
  --region="$REGION" \
  --update-env-vars="REGION_PRESET=europe"
```

Verify the live tiles at `https://<PROJECT_ID>.web.app/api/segments`.

### Optional: Weekly Automatic Segment Refresh

Keep your European `.rd5` maps up to date automatically every Sunday at 03:00 UTC:

```bash
gcloud scheduler jobs create http brouter-weekly-segment-sync \
  --location="$REGION" \
  --schedule="0 3 * * 0" \
  --uri="https://${REGION}-run.googleapis.com/apis/run.googleapis.com/v1/namespaces/${PROJECT_ID}/jobs/brouter-sync-segments:run" \
  --http-method=POST \
  --oauth-service-account-email="$DEPLOY_SA"
```

---

## 5. Connect `brouter.courses` at INWX

1. Open [Firebase Console](https://console.firebase.google.com/) → **Hosting** → **Add custom domain**.
2. Enter `brouter.courses` (and optionally check **Redirect `www.brouter.courses` to `brouter.courses`**).
3. In your **INWX Dashboard** → **Nameserver** → `brouter.courses`:
   - Add the `TXT` verification record Firebase shows you (Name: `@` or blank, Type: `TXT`).
   - Once verified, add the `A` record(s) (and optional `AAAA` / `www` records) Firebase gives you, and remove any default INWX parking `A`/`AAAA` records for `@`.
4. Firebase automatically provisions a free Let's Encrypt TLS certificate (typically 15–60 minutes after DNS propagates).

---

## 6. Connect an MCP Client to `https://brouter.courses/mcp`

Your Cloud Run deployment runs `/mcp` in **stateless Streamable HTTP JSON mode** (`--mcp-stateless`), so tool calls work reliably across scale-to-zero and multiple Cloud Run instances without sticky sessions or long-lived SSE streams.

### MCP Client Configuration (Claude Desktop / Cursor / VS Code / Codex)

```json
{
  "mcpServers": {
    "brouter": {
      "url": "https://brouter.courses/mcp",
      "headers": {
        "Authorization": "Bearer YOUR_BROUTER_MCP_TOKEN"
      }
    }
  }
}
```

### Quick `curl` Smoke Test

```bash
MCP_TOKEN="$(gcloud secrets versions access latest --secret=brouter-mcp-token)"

curl -sS -X POST https://brouter.courses/mcp \
  -H "Authorization: Bearer ${MCP_TOKEN}" \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' | jq '.result.tools[].name'
```

To rotate the token later, add a new version to Secret Manager and restart or redeploy Cloud Run:

```bash
openssl rand -hex 32 | tr -d '\n' | gcloud secrets versions add brouter-mcp-token --data-file=-
```

---

## 7. Protect Your Credits (Recommended)

`--max-instances=4` in [`.github/workflows/deploy.yml`](../.github/workflows/deploy.yml) limits scaling, but four instances running all month would still cost about $650, and ordinary budget alerts only send emails. Set up both of these in **GCP Console → Billing → Budgets & alerts**:

1. A [**spend cap budget**](https://docs.cloud.google.com/billing/docs/how-to/budgets-spend-caps) for this project and the **Cloud Run** service, monthly, e.g. **$20**. When usage passes the amount, Cloud Run pauses until the next month or until you lift the cap. It counts list prices before the free tier, so keep it well above $5, and it can overshoot slightly.
2. An alerts-only budget for the whole project (e.g. **$10/month**) with alerts at **50% / 90% / 100%**, which also covers storage, images and egress.

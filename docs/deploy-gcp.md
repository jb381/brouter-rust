# Deploying on Google Cloud

This is how [brouter.courses](https://brouter.courses/) runs. To run BRouter on your own machine, use the [quick start](../README.md#quick-start) instead.

| Part | Job |
|---|---|
| Firebase Hosting | Serves the web planner and forwards `/brouter`, `/api`, `/mcp` and `/robots.txt` to Cloud Run |
| Cloud Run service `brouter-api` | Calculates routes. It stops when idle and has up to 4 instances. |
| Cloud Run job `brouter-sync-segments` | Downloads the map tiles from `brouter.de`, by hand or weekly |
| Storage bucket for map tiles | About 3 GB for Europe, read-only for the service |
| Storage bucket for custom profiles | Shared by all instances. Profiles are deleted 180 days after their last upload. |
| Secret Manager | Holds the token for `/mcp` |
| GitHub Actions ([`deploy.yml`](../.github/workflows/deploy.yml)) | Deploys when a `v*` tag is pushed or when started by hand. It signs in without stored keys (Workload Identity Federation). |

With low to moderate traffic this costs about $0.50 to $2 per month.

The MCP tool `export_route_gpx` is not available here, because the service has no permanent disk.

## 1. Set up the Google Cloud project

The commands use the names of brouter.courses. For your own installation, change `PROJECT_ID`, set `GITHUB_REPO` to your fork and `PUBLIC_DOMAIN` to your domain. The project needs a billing account before the APIs can be enabled, so run part 1 first, link the account with the commented command, and then continue with part 2.

Run these commands once in a Bash terminal with `gcloud` authenticated (`gcloud auth login`), or directly in **Google Cloud Shell**.

```bash
# --- Configure these values ---
# Project ID and bucket names must be globally unique
export PROJECT_ID="brouter-courses"
export BUCKET="${PROJECT_ID}-segments"
export PROFILES_BUCKET="${PROJECT_ID}-custom-profiles"
# Belgium: Tier-1 pricing, and the region in firebase.json
export REGION="europe-west1"
# Repository that may deploy
export GITHUB_REPO="jb381/brouter-rust"
# Domain of the web planner and the MCP endpoint
export PUBLIC_DOMAIN="brouter.courses"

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

# Create the Bearer token secret for the MCP endpoint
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
echo "=== Save your MCP Bearer token (for https://${PUBLIC_DOMAIN}/mcp) ==="
echo "BROUTER_MCP_TOKEN    = ${MCP_TOKEN}"
```

## 2. Add Firebase Hosting

On the command line:

```bash
npx --yes firebase-tools@13 login
npx --yes firebase-tools@13 projects:addfirebase "$PROJECT_ID"
```

Or open the [Firebase Console](https://console.firebase.google.com/), choose **Add project** and select your existing Google Cloud project.

## 3. Set the GitHub variables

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

You do not need GitHub secrets.

For your own installation, also set `PUBLIC_DOMAIN` to your domain. The others are only needed if you chose different names:

| Variable | Default |
|---|---|
| `PUBLIC_DOMAIN` | `brouter.courses` |
| `GCP_ARTIFACT_REPO` | `brouter` |
| `CLOUD_RUN_SERVICE` | `brouter-api` |
| `SYNC_JOB_NAME` | `brouter-sync-segments` |
| `GCP_MCP_TOKEN_SECRET` | `brouter-mcp-token` |

`firebase.json` contains the service name `brouter-api` and the region `europe-west1`. If you change either, change it there too.

## 4. Deploy and load the map tiles

1. For the first deployment, open **Actions → Deploy (GCP Cloud Run + Firebase Hosting) → Run workflow** in GitHub.
2. Check **Kick off the Cloud Run segment sync job after deploy** and choose the area:
   - `dach`: 4 tiles, about 730 MB, for a quick test
   - `central-europe`: 14 tiles
   - `europe`: 60 tiles, about 3 GB
3. The workflow starts the job but does not wait for it. Follow it with `gcloud run jobs executions list --job=brouter-sync-segments --region="$REGION"`, then check that `https://<PROJECT_ID>.web.app/api/segments` lists the tiles.

Later versions are deployed by a release, see [Releasing](releasing.md).

To load map tiles without deploying, start the job directly:

```bash
gcloud run jobs execute brouter-sync-segments \
  --region="$REGION" \
  --update-env-vars="REGION_PRESET=europe"
```

### Refresh the map tiles every week

This starts the job every Sunday at 03:00 UTC. It downloads missing tiles and those older than 6 days, always for all of Europe.

```bash
gcloud scheduler jobs create http brouter-weekly-segment-sync \
  --location="$REGION" \
  --schedule="0 3 * * 0" \
  --uri="https://${REGION}-run.googleapis.com/apis/run.googleapis.com/v1/namespaces/${PROJECT_ID}/jobs/brouter-sync-segments:run" \
  --http-method=POST \
  --oauth-service-account-email="$DEPLOY_SA"
```

## 5. Connect the domain

These steps use `brouter.courses` and the registrar INWX as the example.

1. Open the [Firebase Console](https://console.firebase.google.com/) → **Hosting** → **Add custom domain**.
2. Enter `brouter.courses`. You can also redirect `www.brouter.courses` to it.
3. In your **INWX Dashboard** → **Nameserver** → `brouter.courses`:
   - Add the `TXT` verification record Firebase shows you (Name: `@` or blank, Type: `TXT`).
   - Once verified, add the `A` record(s) (and optional `AAAA` / `www` records) Firebase gives you, and remove any default INWX parking `A`/`AAAA` records for `@`.
4. Firebase then creates the HTTPS certificate, usually within an hour after the DNS change is visible.

## 6. Connect an MCP client

Add this to your client, with your domain and the token from step 1:

```json
{
  "mcpServers": {
    "brouter": {
      "url": "https://YOUR_DOMAIN/mcp",
      "headers": {
        "Authorization": "Bearer YOUR_BROUTER_MCP_TOKEN"
      }
    }
  }
}
```

To test it from the command line, with `PUBLIC_DOMAIN` set as in step 1:

```bash
MCP_TOKEN="$(gcloud secrets versions access latest --secret=brouter-mcp-token)"

curl -sS -X POST "https://${PUBLIC_DOMAIN:?set it to your domain first}/mcp" \
  -H "Authorization: Bearer ${MCP_TOKEN}" \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' | jq '.result.tools[].name'
```

To change the token, add a new version of the secret and then deploy again:

```bash
openssl rand -hex 32 | tr -d '\n' | gcloud secrets versions add brouter-mcp-token --data-file=-
```

## 7. Limit the costs

`--max-instances=4` in [`.github/workflows/deploy.yml`](../.github/workflows/deploy.yml) limits scaling, but four instances running all month would still cost about $650, and ordinary budget alerts only send emails. Set up both of these in **GCP Console → Billing → Budgets & alerts**:

1. A [**spend cap budget**](https://docs.cloud.google.com/billing/docs/how-to/budgets-spend-caps) for this project and the **Cloud Run** service, monthly, e.g. **$20**. When usage passes the amount, Cloud Run pauses until the next month or until you lift the cap. It counts list prices before the free tier, so keep it well above $5, and it can overshoot slightly.
2. An alerts-only budget for the whole project (e.g. **$10/month**) with alerts at **50% / 90% / 100%**, which also covers storage, images and egress.

## Upgrading an older setup

**Without a bucket for custom profiles** (set up before 1.1.0): Uploaded profiles are lost when an instance stops. Set `PROJECT_ID`, `REGION`, `PROFILES_BUCKET` and `RUNTIME_SA` as in step 1. Then run the commands there that create the profiles bucket, its lifecycle rule and its access rule. Add the GitHub variable `GCS_PROFILES_BUCKET` and deploy again.

**Without deployments from tags** (set up before 0.4.0): Set `PROJECT_ID` and `GITHUB_REPO` as in step 1, then allow GitHub Actions to sign in from tags:

```bash
gcloud iam workload-identity-pools providers update-oidc github-provider \
  --project="$PROJECT_ID" \
  --location="global" \
  --workload-identity-pool="github-pool" \
  --attribute-condition="assertion.repository=='${GITHUB_REPO}' && (assertion.ref=='refs/heads/main' || assertion.ref.startsWith('refs/tags/v'))"
```

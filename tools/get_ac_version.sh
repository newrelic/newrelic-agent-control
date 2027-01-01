#!/usr/bin/env bash
# Print the Agent Control version from the config of the latest deployment of a fleet.
#
# 1. NerdGraph entitySearch: list the fleet's FLEET_DEPLOYMENT entities. Their tags carry
#    agentControlConfigurationVersion.id, phase, metadata.createdAt and scope.id (organization id).
# 2. Pick the newest COMPLETED (active) deployment.
# 3. Blob API: GET .../AgentConfigurationVersions/<id> returns the YAML body; its top-level `version` is printed.
# If the fleet has no (matching) deployment, the current version of the selected release channel and platform
# is printed instead, read from instrumentationMetadata.releaseChannels.
#
# Usage:
#   NR_API_KEY=NRAK-... FLEET_ID=<fleet entity guid> ./tools/get_ac_version.sh
#
# Variables:
#   NR_API_KEY       (required) User API key for the target environment.
#   FLEET_ID         (required) Fleet entity id.
#   SHOW_CONFIG      Set to any value to also print the full YAML to stderr.
#   CHANNEL          Release channel used when the fleet has no deployment. Default: REGULAR (the service default,
#                    a warning is printed to stderr); set it to the organization's selected channel.
#   PLATFORM         HOST | KUBERNETESCLUSTER. Picks the channel's current version for that platform. Default: read
#                    from the fleet's managedEntityType tag (APPLICATION counts as KUBERNETESCLUSTER, as in the service).
#   IM_NERDGRAPH_URL NerdGraph endpoint that exposes instrumentationMetadata (release channels).
#                    Default: https://nerd-graph.staging-service.nr-ops.net/graphql (internal network only).
#   NERDGRAPH_URL    Default: staging. prod: https://api.newrelic.com/graphql
#   BLOB_API_URL     Default: staging. prod: https://blob-api.service.newrelic.com
set -euo pipefail

: "${NR_API_KEY:?set NR_API_KEY to a user API key for the target environment}"
: "${FLEET_ID:?set FLEET_ID to the fleet entity id}"
NERDGRAPH_URL="${NERDGRAPH_URL:-https://staging-api.newrelic.com/graphql}"
BLOB_API_URL="${BLOB_API_URL:-https://blob-api.staging-service.newrelic.com}"
IM_NERDGRAPH_URL="${IM_NERDGRAPH_URL:-https://nerd-graph.staging-service.nr-ops.net/graphql}"
CHANNEL="${CHANNEL:-}"
PLATFORM="${PLATFORM:-}"

read -r -d '' QUERY <<'EOF' || true
query FleetDeployments($q: String!) {
  actor {
    entitySearch(query: $q) {
      count
      results {
        nextCursor
        entities { guid name tags { key values } }
      }
    }
  }
}
EOF

BODY=$(jq -n --arg q "$QUERY" --arg search "type='FLEET_DEPLOYMENT' AND tags.fleetId = '$FLEET_ID'" \
  '{query: $q, variables: {q: $search}}')

RESPONSE=$(curl -sS --fail-with-body "$NERDGRAPH_URL" \
  -H 'Content-Type: application/json' \
  -H "API-Key: $NR_API_KEY" \
  -d "$BODY")

# Flatten each entity's tags into an object and keep the newest matching deployment
DEPLOYMENT=$(jq -c '
  (.data.actor.entitySearch.results.entities // [])
  | map(. as $e | (($e.tags // []) | map({(.key): .values[0]}) | add // {}) + {guid: $e.guid, name: $e.name})
  | map(select(.phase == "COMPLETED"))
  | sort_by(.["metadata.createdAt"] | tonumber)
  | last // empty
' <<<"$RESPONSE")

if [[ -z "$DEPLOYMENT" ]]; then
  # No deployment yet: the version a deployment would pick is the release channel's current version for the platform
  if [[ -z "$CHANNEL" ]]; then
    CHANNEL=REGULAR
    echo "CHANNEL not set, using $CHANNEL (the service default)" >&2
  fi
  if [[ -z "$PLATFORM" ]]; then
    FLEET_RESPONSE=$(curl -sS --fail-with-body "$NERDGRAPH_URL" \
      -H 'Content-Type: application/json' \
      -H "API-Key: $NR_API_KEY" \
      -d "$(jq -n --arg id "$FLEET_ID" '{query: "query($id: EntityGuid!) { actor { entity(guid: $id) { tags { key values } } } }", variables: {id: $id}}')")
    PLATFORM=$(jq -r '
      (.data.actor.entity.tags // [])
      | map(select(.key | ascii_downcase | test("managedentitytype")))
      | .[0].values[0] // empty | ascii_upcase
      | if . == "APPLICATION" then "KUBERNETESCLUSTER" else . end
    ' <<<"$FLEET_RESPONSE")
    if [[ -z "$PLATFORM" ]]; then
      echo "Could not read the platform from the fleet tags, set PLATFORM=HOST|KUBERNETESCLUSTER. Response:" >&2
      jq . <<<"$FLEET_RESPONSE" >&2
      exit 1
    fi
  fi
  CHANNEL_QUERY='{ actor { instrumentationMetadata { releaseChannels(filter: {agentType: {eq: "NRAgentControl"}}) { items { channel currentVersions { agentVersion platform } } } } } }'
  CHANNEL_RESPONSE=$(curl -sS --fail-with-body "$IM_NERDGRAPH_URL" \
    -H 'Content-Type: application/json' \
    -H "API-Key: $NR_API_KEY" \
    -H 'Nerd-Graph-Unsafe-Experimental-Opt-In: InstrumentationMetadata' \
    -d "$(jq -n --arg q "$CHANNEL_QUERY" '{query: $q}')")

  VERSION=$(jq -r --arg channel "$CHANNEL" --arg platform "$PLATFORM" '
    (.data.actor.instrumentationMetadata.releaseChannels.items // [])
    | map(select((.channel | ascii_upcase) == ($channel | ascii_upcase)))
    | (.[0].currentVersions // [])
    | map(select(.platform == $platform))
    | .[0].agentVersion // empty
  ' <<<"$CHANNEL_RESPONSE")
  if [[ -z "$VERSION" ]]; then
    echo "No deployment for fleet $FLEET_ID and no version for channel '$CHANNEL' on platform '$PLATFORM'. Response:" >&2
    jq . <<<"$CHANNEL_RESPONSE" >&2
    exit 1
  fi
  echo "$VERSION"
  exit 0
fi

CONFIG_VERSION_ID=$(jq -r '.["agentControlConfigurationVersion.id"] // empty' <<<"$DEPLOYMENT")
ORGANIZATION_ID=$(jq -r '.["scope.id"] // empty' <<<"$DEPLOYMENT")
if [[ -z "$CONFIG_VERSION_ID" || -z "$ORGANIZATION_ID" ]]; then
  echo "Deployment has no agentControlConfigurationVersion.id or scope.id tag:" >&2
  jq . <<<"$DEPLOYMENT" >&2
  exit 1
fi

CONFIG_YAML=$(curl -sS --fail-with-body \
  "$BLOB_API_URL/v1/e/organizations/$ORGANIZATION_ID/AgentConfigurationVersions/$CONFIG_VERSION_ID" \
  -H "API-Key: $NR_API_KEY")

if [[ -n "${SHOW_CONFIG:-}" ]]; then
  echo "$CONFIG_YAML" >&2
fi

# Top-level `version:` only; nested keys are indented so they don't match. Quotes and trailing comments are stripped.
VERSION=$(sed -nE 's/^version:[[:space:]]*"?([^"#[:space:]]+)"?.*/\1/p' <<<"$CONFIG_YAML" | head -n1)
if [[ -z "$VERSION" ]]; then
  echo "No top-level version in the config:" >&2
  echo "$CONFIG_YAML" >&2
  exit 1
fi
echo "$VERSION"

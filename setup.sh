#!/bin/bash
# Stratum One-Command Setup
# Usage: ./setup.sh

set -e

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
BOLD='\033[1m'
NC='\033[0m'

# Clean up temporary .env staging file on failure, EOF, or Ctrl+C
TMP_ENV=""
cleanup() {
    if [ -n "${TMP_ENV:-}" ] && [ -f "$TMP_ENV" ]; then
        rm -f "$TMP_ENV"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

normalize_str() {
    printf '%s' "$1" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' | tr '[:upper:]' '[:lower:]'
}

# Map host.docker.internal to localhost for host-side reachability checks, keeping custom ports
ollama_host_check_url() {
    local url
    url=$(printf '%s' "${1:-}" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    url="${url:-http://localhost:11434}"
    url="${url%/}"
    printf '%s' "$url" | sed -E 's#^(https?://)?[Hh][Oo][Ss][Tt]\.[Dd][Oo][Cc][Kk][Ee][Rr]\.[Ii][Nn][Tt][Ee][Rr][Nn][Aa][Ll]([:/]|$)#\1localhost\2#'
}

abort_eof() {
    echo ""
    echo -e "${RED}✗ Setup aborted: no input received (EOF).${NC}"
    echo -e "  For non-interactive runs, export LLM_PROVIDER=ollama or GROQ_API_KEY=gsk_... before running ./setup.sh"
    exit 1
}

# Read a variable from a .env file without sourcing it
read_env_var() {
    local key="$1"
    local file="$2"
    local line
    line=$(grep -E "^[[:space:]]*${key}=" "$file" 2>/dev/null | tail -n 1 || true)
    if [ -z "$line" ]; then
        return 0
    fi
    local val="${line#*=}"
    val=$(printf '%s' "$val" | sed -e 's/[[:space:]]#.*$//' -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    case "$val" in
        \"*\") val="${val#\"}"; val="${val%\"}" ;;
        \'*\') val="${val#\'}"; val="${val%\'}" ;;
    esac
    printf '%s' "$val"
}

# Set or replace KEY=VALUE in a .env file (macOS and Linux compatible)
set_env_var() {
    local key="$1"
    local val="$2"
    local file="$3"
    local escaped_val
    escaped_val=$(printf '%s' "$val" | sed -e 's/[\\&|]/\\&/g')
    if grep -q "^${key}=" "$file" 2>/dev/null; then
        if [[ "$OSTYPE" == "darwin"* ]]; then
            sed -i '' "s|^${key}=.*|${key}=${escaped_val}|" "$file"
        else
            sed -i "s|^${key}=.*|${key}=${escaped_val}|" "$file"
        fi
    else
        printf '\n%s=%s\n' "$key" "$val" >> "$file"
    fi
}

echo ""
echo -e "${CYAN}${BOLD}╔═══════════════════════════════════════════════════════════╗${NC}"
echo -e "${CYAN}${BOLD}║      Stratum - AI-Powered Log Intelligence                ║${NC}"
echo -e "${CYAN}${BOLD}║          One-Command Docker Setup                         ║${NC}"
echo -e "${CYAN}${BOLD}╚═══════════════════════════════════════════════════════════╝${NC}"
echo ""

# Check Docker
if ! command -v docker &> /dev/null; then
    echo -e "${RED}✗ Docker not found. Please install Docker first.${NC}"
    echo "  Visit: https://docs.docker.com/get-docker/"
    exit 1
fi
echo -e "${GREEN}✓${NC} Docker found"

# Check Docker Compose
if ! docker compose version &> /dev/null; then
    echo -e "${RED}✗ Docker Compose not found.${NC}"
    exit 1
fi
echo -e "${GREEN}✓${NC} Docker Compose found"

# Check/Create .env file (stage in a temp file and move into place only after validation)
if [ ! -f .env ]; then
    echo ""
    echo -e "${YELLOW}Creating .env file from template...${NC}"
    TMP_ENV=$(mktemp .env.tmp.XXXXXX)
    cp .env.example "$TMP_ENV"

    # Determine LLM provider (use exported env vars for non-interactive runs)
    ENV_PROVIDER=$(normalize_str "${LLM_PROVIDER:-}")
    if [ -n "$ENV_PROVIDER" ]; then
        SELECTED_PROVIDER="$ENV_PROVIDER"
    elif [ -n "${GROQ_API_KEY:-}" ]; then
        SELECTED_PROVIDER="groq"
    else
        echo ""
        echo -e "${YELLOW}${BOLD}Choose your LLM provider:${NC}"
        echo -e "   1) ${CYAN}Groq${NC}   (cloud, free API key at https://console.groq.com)"
        echo -e "   2) ${CYAN}Ollama${NC} (local, no API key required)"
        echo ""
        if ! read -r -p "   Select provider [1/2] (default: 1): " PROVIDER_CHOICE; then
            abort_eof
        fi
        PROVIDER_CHOICE_LOWER=$(normalize_str "$PROVIDER_CHOICE")
        case "$PROVIDER_CHOICE_LOWER" in
            ""|"1"|"groq")
                SELECTED_PROVIDER="groq"
                ;;
            "2"|"ollama")
                SELECTED_PROVIDER="ollama"
                ;;
            *)
                echo -e "${RED}✗ Invalid choice. Please enter 1 (groq) or 2 (ollama).${NC}"
                exit 1
                ;;
        esac
    fi

    case "$SELECTED_PROVIDER" in
        groq|ollama)
            set_env_var "LLM_PROVIDER" "$SELECTED_PROVIDER" "$TMP_ENV"
            ;;
        *)
            echo -e "${RED}✗ Unsupported LLM_PROVIDER '${SELECTED_PROVIDER}'. Expected 'groq' or 'ollama'.${NC}"
            exit 1
            ;;
    esac

    if [ "$SELECTED_PROVIDER" = "ollama" ]; then
        mv "$TMP_ENV" .env
        TMP_ENV=""
        echo -e "${GREEN}✓${NC} Configured Ollama as LLM provider in .env"
    else
        if [ -n "${GROQ_API_KEY:-}" ]; then
            GROQ_KEY="$GROQ_API_KEY"
        else
            echo ""
            echo -e "${YELLOW}${BOLD}⚠️  GROQ API KEY REQUIRED${NC}"
            echo -e "   Get a free API key at: ${CYAN}https://console.groq.com${NC}"
            echo ""
            if ! read -r -p "   Enter your Groq API key (gsk_...): " GROQ_KEY; then
                abort_eof
            fi
        fi

        if [[ "$GROQ_KEY" == gsk_* && "$GROQ_KEY" != "gsk_your_api_key_here" ]]; then
            set_env_var "GROQ_API_KEY" "$GROQ_KEY" "$TMP_ENV"
            mv "$TMP_ENV" .env
            TMP_ENV=""
            echo -e "${GREEN}✓${NC} API key saved to .env"
        else
            echo -e "${RED}✗ Invalid API key format (expected gsk_...). No .env file was created.${NC}"
            echo -e "  Run ./setup.sh again or copy .env.example to .env and edit it manually."
            exit 1
        fi
    fi
fi

# Resolve active provider (exported LLM_PROVIDER overrides .env, default groq)
ACTIVE_PROVIDER=$(normalize_str "${LLM_PROVIDER:-}")
if [ -z "$ACTIVE_PROVIDER" ]; then
    ACTIVE_PROVIDER=$(normalize_str "$(read_env_var "LLM_PROVIDER" .env)")
fi
ACTIVE_PROVIDER="${ACTIVE_PROVIDER:-groq}"

case "$ACTIVE_PROVIDER" in
    ollama)
        echo -e "${GREEN}✓${NC} LLM provider configured: ollama (no API key required)"
        OLLAMA_CONFIG_URL="${OLLAMA_URL:-$(read_env_var "OLLAMA_URL" .env)}"
        OLLAMA_CHECK_URL=$(ollama_host_check_url "${OLLAMA_CONFIG_URL:-http://localhost:11434}")
        if curl -sf --max-time 3 "${OLLAMA_CHECK_URL}/api/tags" > /dev/null 2>&1; then
            echo -e "${GREEN}✓${NC} Ollama reachable at ${OLLAMA_CHECK_URL}"
        else
            echo -e "${YELLOW}! Warning: Ollama is not reachable at ${OLLAMA_CHECK_URL}${NC}"
            echo -e "  Make sure Ollama is running (ollama serve) and a model is pulled (e.g. ollama pull llama3.2:3b)"
        fi
        echo -e "  Note (Linux): Ollama must listen on 0.0.0.0 (OLLAMA_HOST=0.0.0.0) for Docker containers to reach it."
        ;;
    groq)
        ACTIVE_GROQ_KEY="${GROQ_API_KEY:-$(read_env_var "GROQ_API_KEY" .env)}"
        if [[ "$ACTIVE_GROQ_KEY" != gsk_* || "$ACTIVE_GROQ_KEY" == "gsk_your_api_key_here" ]]; then
            echo -e "${RED}✗ GROQ_API_KEY not configured in .env${NC}"
            echo -e "   Please edit .env and add your Groq API key (or set LLM_PROVIDER=ollama)"
            exit 1
        fi
        echo -e "${GREEN}✓${NC} Groq API key configured"
        ;;
    *)
        echo -e "${RED}✗ Unsupported LLM_PROVIDER '${ACTIVE_PROVIDER}'. Expected 'groq' or 'ollama'.${NC}"
        exit 1
        ;;
esac

# Export normalized lowercase provider so docker compose inherits it (shell env overrides .env)
export LLM_PROVIDER="$ACTIVE_PROVIDER"

# Prebuilt images come from GHCR (ghcr.io/yedasavg/stratum*). If they cannot be
# pulled (no network, or no images published for this version yet), build them
# from source with docker-compose.build.yml instead.
# Set STRATUM_BUILD_FROM_SOURCE=1 to skip the download and always build.
build_from_source() {
    # Compose only loads docker-compose.override.yml by itself when no -f is
    # given, so pass it along explicitly if there is one.
    local files=(-f docker-compose.yml -f docker-compose.build.yml)
    if [ -f docker-compose.override.yml ]; then
        files+=(-f docker-compose.override.yml)
    fi
    echo -e "${YELLOW}Building images from source (this may take 5-10 minutes on first run)...${NC}"
    echo ""
    docker compose "${files[@]}" build
    echo ""
    echo -e "${YELLOW}Starting services...${NC}"
    docker compose "${files[@]}" up -d
}

STRATUM_IMAGE_TAG="${STRATUM_VERSION:-$(read_env_var "STRATUM_VERSION" .env)}"
STRATUM_IMAGE_TAG="${STRATUM_IMAGE_TAG:-latest}"

echo ""
if [ "${STRATUM_BUILD_FROM_SOURCE:-0}" = "1" ]; then
    echo -e "${YELLOW}STRATUM_BUILD_FROM_SOURCE=1 is set, skipping the image download.${NC}"
    build_from_source
else
    # Stratum's own images (GHCR) decide whether to build from source. The
    # infrastructure images (Docker Hub) are pulled on their own, so a Docker
    # Hub problem is not mistaken for a missing Stratum release.
    echo -e "${YELLOW}Downloading prebuilt images (version: ${STRATUM_IMAGE_TAG})...${NC}"
    echo ""
    if docker compose pull api worker anomaly dashboard; then
        STRATUM_PULLED=1
    else
        STRATUM_PULLED=0
    fi

    echo ""
    echo -e "${YELLOW}Downloading infrastructure images (NATS, ClickHouse, Qdrant)...${NC}"
    echo ""
    if ! docker compose pull nats clickhouse qdrant; then
        echo ""
        echo -e "${YELLOW}! Could not download the infrastructure images from Docker Hub.${NC}"
        echo -e "  This is usually a Docker Hub rate limit or a network problem, not a Stratum issue."
        echo -e "  Continuing: images already on this machine are used, and starting will retry the download."
    fi

    if [ "$STRATUM_PULLED" = "1" ]; then
        echo ""
        echo -e "${YELLOW}Starting services...${NC}"
        docker compose up -d
    else
        echo ""
        echo -e "${YELLOW}! Could not download the Stratum images for version '${STRATUM_IMAGE_TAG}' from ghcr.io.${NC}"
        echo -e "  Possible reasons: no network access to ghcr.io, no images published for this"
        echo -e "  version yet, or the images are not public yet. Falling back to building from source."
        echo ""
        build_from_source
    fi
fi

# Wait for services to be healthy
echo ""
echo -e "${YELLOW}Waiting for services to be ready...${NC}"

# Wait for API to be healthy (max 60 seconds)
ATTEMPTS=0
MAX_ATTEMPTS=60
while [ $ATTEMPTS -lt $MAX_ATTEMPTS ]; do
    if curl -s http://localhost:3000/health > /dev/null 2>&1; then
        break
    fi
    ATTEMPTS=$((ATTEMPTS + 1))
    sleep 1
    echo -ne "\r  Waiting for API... ($ATTEMPTS/$MAX_ATTEMPTS)"
done
echo ""

if [ $ATTEMPTS -eq $MAX_ATTEMPTS ]; then
    echo -e "${RED}✗ API failed to start. Check logs with: docker compose logs api${NC}"
    exit 1
fi

echo ""
echo -e "${GREEN}${BOLD}╔═══════════════════════════════════════════════════════════╗${NC}"
echo -e "${GREEN}${BOLD}║                 🚀 Stratum is Ready!                      ║${NC}"
echo -e "${GREEN}${BOLD}╚═══════════════════════════════════════════════════════════╝${NC}"
echo ""
echo -e "  ${CYAN}Dashboard:${NC}  http://localhost:3001"
echo -e "  ${CYAN}API:${NC}        http://localhost:3000"
echo -e "  ${CYAN}Health:${NC}     http://localhost:3000/health"
echo ""
echo -e "${YELLOW}Commands:${NC}"
echo -e "  docker compose logs -f        # View logs"
echo -e "  docker compose down            # Stop all services"
echo -e "  docker compose --profile demo up -d  # Start with log simulator"
echo ""

# Try to open browser
if [[ "$OSTYPE" == "darwin"* ]]; then
    open http://localhost:3001 2>/dev/null || true
elif command -v xdg-open &> /dev/null; then
    xdg-open http://localhost:3001 2>/dev/null || true
fi

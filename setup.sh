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
    echo -e "  For non-interactive runs, export STRATUM_SETUP=lite (or full) and one of these before running ./setup.sh:"
    echo -e "    LLM_PROVIDER=ollama                       (Ollama on this machine)"
    echo -e "    LLM_PROVIDER=ollama OLLAMA_MODE=bundled   (Ollama in a Docker container)"
    echo -e "    GROQ_API_KEY=gsk_...                      (Groq cloud)"
    exit 1
}

# Add :latest to a model name without a tag, the way Ollama does
ollama_model_with_tag() {
    local name="$1"
    case "${name##*/}" in
        *:*) printf '%s' "$name" ;;
        *) printf '%s:latest' "$name" ;;
    esac
}

# Linux only: true when something listens on the port, but only on loopback
# (127.x or ::1), so Docker containers cannot reach it
listens_only_on_loopback() {
    local port="$1"
    [ "$(uname -s 2> /dev/null)" = "Linux" ] || return 1
    command -v ss > /dev/null 2>&1 || return 1
    local addrs
    addrs=$(ss -ltn 2> /dev/null | awk 'NR > 1 {print $4}' | grep -E ":${port}\$" || true)
    [ -n "$addrs" ] || return 1
    if printf '%s\n' "$addrs" | grep -qvE "^(127\.[0-9.]+|\[::1\])(%[[:alnum:]]+)?:${port}\$"; then
        return 1
    fi
    return 0
}

warn_loopback_only() {
    local port="$1"
    echo ""
    echo -e "${RED}${BOLD}! Ollama on this machine only listens on 127.0.0.1:${port}.${NC}"
    echo -e "${RED}  Docker containers, including the Stratum API, cannot reach it, so chat will not work.${NC}"
    echo -e "  Fix it by making Ollama listen on all interfaces (this also exposes it to your network, so firewall port ${port}):"
    echo -e "    sudo systemctl edit ollama      # add: [Service] Environment=\"OLLAMA_HOST=0.0.0.0\""
    echo -e "    sudo systemctl restart ollama"
    echo -e "  Or run it by hand: OLLAMA_HOST=0.0.0.0 ollama serve"
    echo -e "  Or use the bundled Ollama container instead (option 2)."
    echo ""
}

# True when a comma-separated COMPOSE_PROFILES value includes "ollama"
profiles_include_ollama() {
    case ",$(printf '%s' "${1:-}" | tr -d '[:space:]')," in
        *,ollama,*) return 0 ;;
        *) return 1 ;;
    esac
}

# Make sure the bundled Ollama container has the model. Bounded in time and
# never fatal: Stratum runs without it and chat explains what is missing.
ensure_bundled_model() {
    local model="$1"
    echo ""
    echo -e "${YELLOW}Checking the bundled Ollama container...${NC}"
    local tries=0
    until docker compose exec -T ollama ollama list > /dev/null 2>&1; do
        tries=$((tries + 1))
        if [ "$tries" -ge 60 ]; then
            echo -e "${YELLOW}! The Ollama container did not answer within 60 seconds.${NC}"
            echo -e "  Check it with: docker compose logs ollama"
            echo -e "  Then download the model with: docker compose exec ollama ollama pull ${model}"
            return 0
        fi
        sleep 1
    done

    if docker compose exec -T ollama ollama show "$model" > /dev/null 2>&1; then
        echo -e "${GREEN}✓${NC} Model ${model} is already downloaded"
        return 0
    fi

    local pull_timeout="${OLLAMA_PULL_TIMEOUT:-3600}"
    echo -e "${YELLOW}Downloading the model ${model} into the bundled Ollama container.${NC}"
    echo -e "  This happens once. llama3.2:3b is about 2 GB, bigger models are larger, so it can take a while."
    echo -e "  Gives up after ${pull_timeout} seconds (set OLLAMA_PULL_TIMEOUT to change)."
    echo -e "  If you stop it, finish later with: docker compose exec ollama ollama pull ${model}"

    local -a pull_cmd
    if [ -t 0 ] && [ -t 1 ] && timeout --foreground 1 true > /dev/null 2>&1; then
        # Interactive with GNU timeout: keep the terminal so the progress bar shows
        pull_cmd=(timeout --foreground "$pull_timeout" docker compose exec ollama ollama pull "$model")
    elif command -v timeout > /dev/null 2>&1; then
        pull_cmd=(timeout "$pull_timeout" docker compose exec -T ollama ollama pull "$model")
    else
        # No timeout command (for example stock macOS). ollama pull stops on its own when the network fails.
        pull_cmd=(docker compose exec -T ollama ollama pull "$model")
    fi

    if "${pull_cmd[@]}"; then
        echo -e "${GREEN}✓${NC} Model ${model} downloaded"
        echo -e "  The API checked Ollama at startup, before the download finished, so its log may say"
        echo -e "  the model is not installed. You can ignore that line: chat uses the model now."
    else
        echo -e "${YELLOW}! The model download did not finish.${NC}"
        echo -e "  Stratum is running, but chat will reply with a setup hint until the model is there."
        echo -e "  Retry with: docker compose exec ollama ollama pull ${model}"
    fi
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

# ============================================
# Lite or Full
# ============================================
# Lite: one container (docker-compose.lite.yml), recommended for home labs.
# Full: ClickHouse, Qdrant and NATS (docker-compose.yml), for larger setups.
# An existing install keeps its mode: a .env without COMPOSE_FILE is Full,
# so an upgrade never switches silently (there is no data migration).
LITE_COMPOSE_FILE="docker-compose.lite.yml"
REQUESTED_SETUP=$(normalize_str "${STRATUM_SETUP:-}")
case "$REQUESTED_SETUP" in
    ""|lite|full) ;;
    *)
        echo -e "${RED}✗ Unsupported STRATUM_SETUP '${STRATUM_SETUP}'. Expected 'lite' or 'full'.${NC}"
        exit 1
        ;;
esac

# True when one of the colon-separated COMPOSE_FILE entries is the Lite file,
# by base name, so ./docker-compose.lite.yml and absolute paths count too.
compose_file_is_lite() {
    local entry
    local -a entries=()
    IFS=":" read -r -a entries <<< "${1:-}"
    for entry in "${entries[@]}"; do
        entry=$(printf '%s' "$entry" | tr -d '[:space:]')
        if [ "${entry##*/}" = "$LITE_COMPOSE_FILE" ]; then
            return 0
        fi
    done
    return 1
}

# True when this folder's Full stack has a ClickHouse container (running or stopped)
full_stack_exists() {
    docker compose -f docker-compose.yml ps -a --services 2> /dev/null | grep -qx clickhouse
}

if [ -f .env ]; then
    if compose_file_is_lite "$(read_env_var "COMPOSE_FILE" .env)"; then
        SETUP_MODE="lite"
    else
        SETUP_MODE="full"
    fi
    if [ -n "$REQUESTED_SETUP" ] && [ "$REQUESTED_SETUP" != "$SETUP_MODE" ]; then
        echo -e "${RED}✗ STRATUM_SETUP=${REQUESTED_SETUP}, but this folder already runs Stratum ${SETUP_MODE} (see .env).${NC}"
        echo -e "  Setup does not switch an existing install: logs are not moved between Lite and Full."
        echo -e "  To start over in ${REQUESTED_SETUP} mode, stop the stack (docker compose down), move .env away"
        echo -e "  and run ./setup.sh again."
        exit 1
    fi
    echo -e "${GREEN}✓${NC} Existing install: Stratum ${SETUP_MODE}"
elif [ -n "$REQUESTED_SETUP" ]; then
    SETUP_MODE="$REQUESTED_SETUP"
elif [ ! -t 0 ]; then
    # No terminal to ask: keep a Full stack that is already here, otherwise Lite.
    if full_stack_exists; then
        SETUP_MODE="full"
        echo -e "${GREEN}✓${NC} No terminal to ask: a Full stack (ClickHouse) already exists here, so using Stratum full"
    else
        SETUP_MODE="lite"
        echo -e "${GREEN}✓${NC} No terminal to ask: using Stratum lite (set STRATUM_SETUP=full for the Full stack)"
    fi
else
    DEFAULT_SETUP_CHOICE="1"
    if full_stack_exists; then
        # A Full stack from an earlier setup is here, only .env is missing
        DEFAULT_SETUP_CHOICE="2"
        echo ""
        echo -e "${YELLOW}! A Full Stratum stack (ClickHouse) already exists in this folder, so Full is the default.${NC}"
    fi
    echo ""
    echo -e "${YELLOW}${BOLD}Choose how to run Stratum:${NC}"
    echo -e "   1) ${CYAN}Lite${NC}  one container, recommended for home labs (dashboard and API on port 3000)"
    echo -e "   2) ${CYAN}Full${NC}  ClickHouse, Qdrant and NATS, for larger setups (dashboard on port 3001)"
    echo ""
    if ! read -r -p "   Select [1/2] (default: ${DEFAULT_SETUP_CHOICE}): " SETUP_CHOICE; then
        abort_eof
    fi
    SETUP_CHOICE=$(normalize_str "$SETUP_CHOICE")
    SETUP_CHOICE="${SETUP_CHOICE:-$DEFAULT_SETUP_CHOICE}"
    case "$SETUP_CHOICE" in
        "1"|"lite") SETUP_MODE="lite" ;;
        "2"|"full") SETUP_MODE="full" ;;
        *)
            echo -e "${RED}✗ Invalid choice. Please enter 1 or 2.${NC}"
            exit 1
            ;;
    esac
fi

# Check/Create .env file (stage in a temp file and move into place only after validation)
if [ ! -f .env ]; then
    echo ""
    echo -e "${YELLOW}Creating .env file from template...${NC}"
    TMP_ENV=$(mktemp .env.tmp.XXXXXX)
    cp .env.example "$TMP_ENV"
    if [ "$SETUP_MODE" = "lite" ]; then
        set_env_var "COMPOSE_FILE" "$LITE_COMPOSE_FILE" "$TMP_ENV"
    fi

    # Determine LLM provider (use exported env vars for non-interactive runs)
    ENV_PROVIDER=$(normalize_str "${LLM_PROVIDER:-}")
    ENV_OLLAMA_MODE=$(normalize_str "${OLLAMA_MODE:-}")
    SELECTED_OLLAMA_MODE=""
    if [ -n "$ENV_PROVIDER" ]; then
        SELECTED_PROVIDER="$ENV_PROVIDER"
    elif [ -n "${GROQ_API_KEY:-}" ]; then
        SELECTED_PROVIDER="groq"
    elif [ -n "$ENV_OLLAMA_MODE" ]; then
        SELECTED_PROVIDER="ollama"
    else
        # Suggest the host Ollama when one is already running, otherwise the container
        DEFAULT_CHOICE="2"
        if curl -sf --max-time 2 "http://localhost:11434/api/tags" > /dev/null 2>&1; then
            DEFAULT_CHOICE="1"
            if listens_only_on_loopback 11434; then
                warn_loopback_only 11434
                LOOPBACK_WARNED="1"
            fi
        fi
        echo ""
        echo -e "${YELLOW}${BOLD}Choose where Stratum's AI model runs:${NC}"
        echo -e "   1) ${CYAN}Ollama on this machine${NC}  (already installed, runs locally)"
        echo -e "   2) ${CYAN}Ollama in Docker${NC}        (bundled container, runs locally, downloads a ~2 GB model once)"
        echo -e "   3) ${CYAN}Groq cloud${NC}              (optional, fast, free API key, sends log snippets to Groq)"
        echo -e "   With Ollama, nothing leaves your machine. After the first download of images and the model, it works offline."
        echo ""
        if ! read -r -p "   Select [1/2/3] (default: ${DEFAULT_CHOICE}): " PROVIDER_CHOICE; then
            abort_eof
        fi
        PROVIDER_CHOICE_LOWER=$(normalize_str "$PROVIDER_CHOICE")
        if [ -z "$PROVIDER_CHOICE_LOWER" ]; then
            PROVIDER_CHOICE_LOWER="$DEFAULT_CHOICE"
        fi
        case "$PROVIDER_CHOICE_LOWER" in
            "1"|"ollama"|"local"|"host")
                SELECTED_PROVIDER="ollama"
                SELECTED_OLLAMA_MODE="host"
                ;;
            "2"|"bundled"|"docker"|"container")
                SELECTED_PROVIDER="ollama"
                SELECTED_OLLAMA_MODE="bundled"
                ;;
            "3"|"groq")
                SELECTED_PROVIDER="groq"
                ;;
            *)
                echo -e "${RED}✗ Invalid choice. Please enter 1, 2 or 3.${NC}"
                exit 1
                ;;
        esac
    fi

    case "$SELECTED_PROVIDER" in
        groq|ollama)
            set_env_var "LLM_PROVIDER" "$SELECTED_PROVIDER" "$TMP_ENV"
            ;;
        *)
            echo -e "${RED}✗ Unsupported LLM_PROVIDER '${SELECTED_PROVIDER}'. Expected 'ollama' or 'groq'.${NC}"
            exit 1
            ;;
    esac

    if [ "$SELECTED_PROVIDER" = "ollama" ]; then
        if [ -z "$SELECTED_OLLAMA_MODE" ]; then
            case "$ENV_OLLAMA_MODE" in
                ""|"host"|"local") SELECTED_OLLAMA_MODE="host" ;;
                "bundled"|"docker"|"container") SELECTED_OLLAMA_MODE="bundled" ;;
                *)
                    echo -e "${RED}✗ Unsupported OLLAMA_MODE '${ENV_OLLAMA_MODE}'. Expected 'host' or 'bundled'.${NC}"
                    exit 1
                    ;;
            esac
        fi
        if [ -n "${OLLAMA_MODEL:-}" ]; then
            set_env_var "OLLAMA_MODEL" "$OLLAMA_MODEL" "$TMP_ENV"
        fi
        if [ "$SELECTED_OLLAMA_MODE" = "bundled" ]; then
            set_env_var "COMPOSE_PROFILES" "ollama" "$TMP_ENV"
            set_env_var "OLLAMA_URL" "http://ollama:11434" "$TMP_ENV"
        elif [ -n "${OLLAMA_URL:-}" ]; then
            set_env_var "OLLAMA_URL" "$OLLAMA_URL" "$TMP_ENV"
        fi
        mv "$TMP_ENV" .env
        TMP_ENV=""
        if [ "$SELECTED_OLLAMA_MODE" = "bundled" ]; then
            echo -e "${GREEN}✓${NC} Configured the bundled Ollama container as LLM provider in .env"
        else
            echo -e "${GREEN}✓${NC} Configured Ollama on this machine as LLM provider in .env"
        fi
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

# Resolve active provider (exported LLM_PROVIDER overrides .env, default ollama)
ACTIVE_PROVIDER=$(normalize_str "${LLM_PROVIDER:-}")
if [ -z "$ACTIVE_PROVIDER" ]; then
    ACTIVE_PROVIDER=$(normalize_str "$(read_env_var "LLM_PROVIDER" .env)")
fi
if [ -z "$ACTIVE_PROVIDER" ]; then
    # Before 0.2 the default was Groq. Warn instead of switching silently.
    OLD_GROQ_KEY="${GROQ_API_KEY:-$(read_env_var "GROQ_API_KEY" .env)}"
    if [[ "$OLD_GROQ_KEY" == gsk_* && "$OLD_GROQ_KEY" != "gsk_your_api_key_here" ]]; then
        echo -e "${YELLOW}${BOLD}! LLM_PROVIDER is not set, so Stratum now uses Ollama (the new default).${NC}"
        echo -e "${YELLOW}  Your .env has a GROQ_API_KEY. To keep using Groq, add LLM_PROVIDER=groq to .env.${NC}"
    fi
fi
ACTIVE_PROVIDER="${ACTIVE_PROVIDER:-ollama}"

BUNDLED_OLLAMA=""
case "$ACTIVE_PROVIDER" in
    ollama)
        echo -e "${GREEN}✓${NC} LLM provider configured: ollama (no API key required)"
        ACTIVE_OLLAMA_MODEL="${OLLAMA_MODEL:-$(read_env_var "OLLAMA_MODEL" .env)}"
        ACTIVE_OLLAMA_MODEL="${ACTIVE_OLLAMA_MODEL:-llama3.2:3b}"
        OLLAMA_CONFIG_URL="${OLLAMA_URL:-$(read_env_var "OLLAMA_URL" .env)}"
        ACTIVE_PROFILES="${COMPOSE_PROFILES:-$(read_env_var "COMPOSE_PROFILES" .env)}"
        if profiles_include_ollama "$ACTIVE_PROFILES"; then
            BUNDLED_OLLAMA="1"
            # Shell values override .env in Compose, so keep "ollama" in the profiles
            export COMPOSE_PROFILES="$ACTIVE_PROFILES"
            echo -e "${GREEN}✓${NC} Using the bundled Ollama container (model: ${ACTIVE_OLLAMA_MODEL})"
            OLLAMA_URL_HOST=$(printf '%s' "${OLLAMA_CONFIG_URL%/}" | sed -E 's#^https?://##; s#[:/].*$##')
            if [ "$OLLAMA_URL_HOST" != "ollama" ]; then
                echo -e "${YELLOW}! Warning: OLLAMA_URL is '${OLLAMA_CONFIG_URL}', so the API will not use the bundled container.${NC}"
                echo -e "  Set OLLAMA_URL=http://ollama:11434 in .env to use it."
            fi
            if command -v nvidia-smi > /dev/null 2>&1; then
                echo -e "  NVIDIA GPU found. To let Ollama use it, add this line to .env and run ./setup.sh again:"
                if [ "$SETUP_MODE" = "lite" ]; then
                    echo -e "    COMPOSE_FILE=${LITE_COMPOSE_FILE}:docker-compose.gpu.yml"
                else
                    echo -e "    COMPOSE_FILE=docker-compose.yml:docker-compose.gpu.yml"
                fi
                echo -e "  (needs the NVIDIA Container Toolkit; see docker-compose.gpu.yml)"
            fi
        else
            OLLAMA_CHECK_URL=$(ollama_host_check_url "${OLLAMA_CONFIG_URL:-http://localhost:11434}")
            if OLLAMA_TAGS=$(curl -sf --max-time 3 "${OLLAMA_CHECK_URL}/api/tags" 2> /dev/null); then
                echo -e "${GREEN}✓${NC} Ollama reachable at ${OLLAMA_CHECK_URL}"
                OLLAMA_CHECK_HOST=$(printf '%s' "$OLLAMA_CHECK_URL" | sed -E 's#^https?://##; s#^[^@/]*@##; s#[:/].*$##')
                OLLAMA_CHECK_PORT=$(printf '%s' "$OLLAMA_CHECK_URL" | sed -E 's#^https?://##; s#^[^@/]*@##; s#/.*$##' | sed -nE 's#.*:([0-9]+)$#\1#p')
                case "$OLLAMA_CHECK_HOST" in
                    localhost|127.0.0.1)
                        if [ -z "${LOOPBACK_WARNED:-}" ] && listens_only_on_loopback "${OLLAMA_CHECK_PORT:-11434}"; then
                            warn_loopback_only "${OLLAMA_CHECK_PORT:-11434}"
                        fi
                        ;;
                esac
                WANTED_MODEL=$(ollama_model_with_tag "$ACTIVE_OLLAMA_MODEL")
                if printf '%s' "$OLLAMA_TAGS" | tr -d '[:space:]' | grep -qiF "\"name\":\"${WANTED_MODEL}\""; then
                    echo -e "${GREEN}✓${NC} Model ${ACTIVE_OLLAMA_MODEL} is installed"
                else
                    echo -e "${YELLOW}! Warning: the model ${ACTIVE_OLLAMA_MODEL} is not installed in Ollama yet.${NC}"
                    echo -e "  Run: ollama pull ${ACTIVE_OLLAMA_MODEL}"
                fi
            else
                echo -e "${YELLOW}! Warning: Ollama is not reachable at ${OLLAMA_CHECK_URL}${NC}"
                echo -e "  Make sure Ollama is running (ollama serve) and the model is pulled (ollama pull ${ACTIVE_OLLAMA_MODEL})"
                echo -e "  No Ollama installed? Use the bundled container: delete .env and run ./setup.sh again, choosing option 2."
            fi
            echo -e "  Note (Linux): Ollama must listen on 0.0.0.0 (OLLAMA_HOST=0.0.0.0) for Docker containers to reach it."
        fi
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
        echo -e "${RED}✗ Unsupported LLM_PROVIDER '${ACTIVE_PROVIDER}'. Expected 'ollama' or 'groq'.${NC}"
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
    local files=()
    if [ "$SETUP_MODE" = "lite" ]; then
        # Keep extra files from COMPOSE_FILE (socket proxy, GPU), then build
        local entry
        local IFS=":"
        for entry in $ACTIVE_COMPOSE_FILE; do
            [ -n "$entry" ] && files+=(-f "$entry")
        done
        unset IFS
        files+=(-f docker-compose.lite.build.yml)
    else
        files=(-f docker-compose.yml -f docker-compose.build.yml)
    fi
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

# Full needs the Full Compose file. If COMPOSE_FILE (from .env or the shell)
# names something else, stop here instead of pulling the wrong services or
# building from source.
if [ "$SETUP_MODE" = "full" ]; then
    if ! FULL_SERVICES=$(docker compose config --services 2> /dev/null); then
        echo -e "${RED}✗ docker compose config failed for this folder. Run it yourself to see why:${NC}"
        echo -e "    docker compose config --services"
        exit 1
    fi
    if ! printf '%s\n' "$FULL_SERVICES" | grep -qx api; then
        echo -e "${RED}✗ This is a Full install, but the Compose setup here has no 'api' service.${NC}"
        echo -e "  COMPOSE_FILE is '${COMPOSE_FILE:-$(read_env_var "COMPOSE_FILE" .env)}'. Full needs docker-compose.yml"
        echo -e "  (plus optional overrides such as docker-compose.gpu.yml). Fix COMPOSE_FILE in .env"
        echo -e "  (or unset it in your shell) and run ./setup.sh again."
        exit 1
    fi
fi

STRATUM_IMAGE_TAG="${STRATUM_VERSION:-$(read_env_var "STRATUM_VERSION" .env)}"
STRATUM_IMAGE_TAG="${STRATUM_IMAGE_TAG:-latest}"

if [ "$SETUP_MODE" = "lite" ]; then
    # Compose reads COMPOSE_FILE from .env; a value exported in the shell
    # would win, so set it from .env explicitly.
    ACTIVE_COMPOSE_FILE="$(read_env_var "COMPOSE_FILE" .env)"
    ACTIVE_COMPOSE_FILE="${ACTIVE_COMPOSE_FILE:-$LITE_COMPOSE_FILE}"
    export COMPOSE_FILE="$ACTIVE_COMPOSE_FILE"
    STRATUM_SERVICES=(stratum)
    DASHBOARD_URL="http://localhost:3000"
    LOGS_SERVICE="stratum"
else
    STRATUM_SERVICES=(api worker anomaly dashboard)
    DASHBOARD_URL="http://localhost:3001"
    LOGS_SERVICE="api"
fi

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
    if docker compose pull "${STRATUM_SERVICES[@]}"; then
        STRATUM_PULLED=1
    else
        STRATUM_PULLED=0
    fi

    if [ "$SETUP_MODE" = "full" ]; then
        echo ""
        echo -e "${YELLOW}Downloading infrastructure images (NATS, ClickHouse, Qdrant)...${NC}"
        echo ""
        if ! docker compose pull nats clickhouse qdrant; then
            echo ""
            echo -e "${YELLOW}! Could not download the infrastructure images from Docker Hub.${NC}"
            echo -e "  This is usually a Docker Hub rate limit or a network problem, not a Stratum issue."
            echo -e "  Continuing: images already on this machine are used, and starting will retry the download."
        fi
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
    echo -e "${RED}✗ API failed to start. Check logs with: docker compose logs ${LOGS_SERVICE}${NC}"
    exit 1
fi

if [ -n "$BUNDLED_OLLAMA" ]; then
    ensure_bundled_model "$ACTIVE_OLLAMA_MODEL"
fi

echo ""
echo -e "${GREEN}${BOLD}╔═══════════════════════════════════════════════════════════╗${NC}"
echo -e "${GREEN}${BOLD}║                 🚀 Stratum is Ready!                      ║${NC}"
echo -e "${GREEN}${BOLD}╚═══════════════════════════════════════════════════════════╝${NC}"
echo ""
echo -e "  ${CYAN}Dashboard:${NC}  ${DASHBOARD_URL}"
echo -e "  ${CYAN}API:${NC}        http://localhost:3000"
echo -e "  ${CYAN}Health:${NC}     http://localhost:3000/health"
echo ""
echo -e "${YELLOW}Commands:${NC}"
echo -e "  docker compose logs -f        # View logs"
echo -e "  docker compose down            # Stop all services"
if [ "$SETUP_MODE" = "lite" ]; then
    echo -e "  Logs of the other containers on this machine are collected automatically."
    echo -e "  Label a container stratum.ignore=true to skip it."
elif [ -n "$BUNDLED_OLLAMA" ]; then
    echo -e "  docker compose --profile ollama --profile demo up -d  # Start with log simulator"
else
    echo -e "  docker compose --profile demo up -d  # Start with log simulator"
fi
echo ""

# Try to open browser
if [[ "$OSTYPE" == "darwin"* ]]; then
    open "$DASHBOARD_URL" 2>/dev/null || true
elif command -v xdg-open &> /dev/null; then
    xdg-open "$DASHBOARD_URL" 2>/dev/null || true
fi

#!/bin/bash
# Stratum Quick Start Script

set -e

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m' # No Color
BOLD='\033[1m'

normalize_str() {
    printf '%s' "$1" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' | tr '[:upper:]' '[:lower:]'
}

ollama_host_check_url() {
    local url
    url=$(printf '%s' "${1:-}" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    url="${url:-http://localhost:11434}"
    url="${url%/}"
    printf '%s' "$url" | sed -E 's#^(https?://)?[Hh][Oo][Ss][Tt]\.[Dd][Oo][Cc][Kk][Ee][Rr]\.[Ii][Nn][Tt][Ee][Rr][Nn][Aa][Ll]([:/]|$)#\1localhost\2#'
}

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

echo ""
echo -e "${CYAN}${BOLD}╔═══════════════════════════════════════════════════════════╗${NC}"
echo -e "${CYAN}${BOLD}║           Stratum - AI-Powered Log Analysis               ║${NC}"
echo -e "${CYAN}${BOLD}╚═══════════════════════════════════════════════════════════╝${NC}"
echo ""

# Check prerequisites
check_prereqs() {
    echo -e "${YELLOW}Checking prerequisites...${NC}"
    
    # Check Docker
    if ! command -v docker &> /dev/null; then
        echo -e "${RED}✗ Docker not found. Please install Docker first.${NC}"
        exit 1
    fi
    echo -e "${GREEN}✓${NC} Docker found"
    
    # Check Docker Compose
    if ! docker compose version &> /dev/null; then
        echo -e "${RED}✗ Docker Compose not found. Please install Docker Compose.${NC}"
        exit 1
    fi
    echo -e "${GREEN}✓${NC} Docker Compose found"
    
    # Check Rust
    if ! command -v cargo &> /dev/null; then
        echo -e "${RED}✗ Rust not found. Please install Rust first.${NC}"
        echo "  Visit: https://rustup.rs"
        exit 1
    fi
    echo -e "${GREEN}✓${NC} Rust found"
    
    # Check .env for LLM configuration
    if [ ! -f .env ]; then
        if [ ! -f .env.example ]; then
            echo -e "${RED}✗ No .env or .env.example found. Run this from the Stratum folder.${NC}"
            exit 1
        fi
        cp .env.example .env
        echo -e "${YELLOW}! No .env file found. Created one from .env.example.${NC}"
        echo -e "${YELLOW}  It uses Ollama on this machine (local, no API key). Edit .env to use the${NC}"
        echo -e "${YELLOW}  bundled Ollama container (COMPOSE_PROFILES=ollama) or Groq (LLM_PROVIDER=groq).${NC}"
    fi

    local provider
    provider=$(normalize_str "${LLM_PROVIDER:-}")
    if [ -z "$provider" ]; then
        provider=$(normalize_str "$(read_env_var "LLM_PROVIDER" .env)")
    fi
    if [ -z "$provider" ]; then
        # Before 0.2 the default was Groq. Warn instead of switching silently.
        local old_groq_key
        old_groq_key="${GROQ_API_KEY:-$(read_env_var "GROQ_API_KEY" .env)}"
        if [[ "$old_groq_key" == gsk_* && "$old_groq_key" != "gsk_your_api_key_here" ]]; then
            echo -e "${YELLOW}! LLM_PROVIDER is not set, so Stratum now uses Ollama (the new default).${NC}"
            echo -e "${YELLOW}  Your .env has a GROQ_API_KEY. To keep using Groq, add LLM_PROVIDER=groq to .env.${NC}"
        fi
    fi
    provider="${provider:-ollama}"

    case "$provider" in
        ollama)
            echo -e "${GREEN}✓${NC} LLM provider configured: ollama (no API key required)"
            local ollama_config_url ollama_check_url ollama_model profiles
            ollama_config_url="${OLLAMA_URL:-$(read_env_var "OLLAMA_URL" .env)}"
            ollama_model="${OLLAMA_MODEL:-$(read_env_var "OLLAMA_MODEL" .env)}"
            ollama_model="${ollama_model:-llama3.2:3b}"
            profiles="${COMPOSE_PROFILES:-$(read_env_var "COMPOSE_PROFILES" .env)}"
            case ",$(printf '%s' "$profiles" | tr -d '[:space:]')," in
                *,ollama,*)
                    # This script runs the API on this machine (./dev.sh), where the
                    # Compose name "ollama" does not resolve.
                    local ollama_url_host
                    ollama_url_host=$(printf '%s' "${ollama_config_url%/}" | sed -E 's#^https?://##; s#^[^@/]*@##; s#[:/].*$##')
                    if [ "$ollama_url_host" = "ollama" ]; then
                        echo -e "${YELLOW}! Bundled Ollama container: OLLAMA_URL=${ollama_config_url} only works inside Docker.${NC}"
                        local host_port
                        host_port="${STRATUM_OLLAMA_HOST_PORT:-$(read_env_var "STRATUM_OLLAMA_HOST_PORT" .env)}"
                        echo -e "  ./dev.sh runs the API on this machine and switches to http://localhost:${host_port:-11435}"
                        echo -e "  (the container's host-only port) for you. Use that URL for other runs outside Docker."
                    else
                        echo -e "${GREEN}✓${NC} Using the bundled Ollama container"
                    fi
                    echo -e "  First run only, download the model: docker compose exec ollama ollama pull ${ollama_model}"
                    ;;
                *)
                    ollama_check_url=$(ollama_host_check_url "${ollama_config_url:-http://localhost:11434}")
                    if curl -sf --max-time 3 "${ollama_check_url}/api/tags" > /dev/null 2>&1; then
                        echo -e "${GREEN}✓${NC} Ollama reachable at ${ollama_check_url}"
                    else
                        echo -e "${YELLOW}! Warning: Ollama is not reachable at ${ollama_check_url}${NC}"
                        echo -e "  Make sure Ollama is running (ollama serve) and the model is pulled (ollama pull ${ollama_model})"
                        echo -e "  Or use the bundled container: set COMPOSE_PROFILES=ollama and OLLAMA_URL=http://ollama:11434 in .env"
                    fi
                    echo -e "  Note (Linux): Ollama must listen on 0.0.0.0 (OLLAMA_HOST=0.0.0.0) for Docker containers to reach it."
                    ;;
            esac
            ;;
        groq)
            local groq_key
            groq_key="${GROQ_API_KEY:-$(read_env_var "GROQ_API_KEY" .env)}"
            if [[ "$groq_key" != gsk_* || "$groq_key" == "gsk_your_api_key_here" ]]; then
                echo -e "${YELLOW}! GROQ_API_KEY not configured properly in .env${NC}"
                echo -e "${YELLOW}  Please add your Groq API key to .env (or set LLM_PROVIDER=ollama)${NC}"
                echo -e "${YELLOW}  Get one free at: https://console.groq.com${NC}"
                exit 1
            fi
            echo -e "${GREEN}✓${NC} GROQ_API_KEY configured"
            ;;
        *)
            echo -e "${RED}✗ Unsupported LLM_PROVIDER '${provider}'. Expected 'ollama' or 'groq'.${NC}"
            exit 1
            ;;
    esac

    export LLM_PROVIDER="$provider"
    
    echo ""
}

# Start infrastructure
start_infra() {
    echo -e "${YELLOW}Starting infrastructure services...${NC}"
    # Only the infrastructure: the Stratum services run on the host via
    # ./dev.sh, so their images are not needed here.
    docker compose up -d nats clickhouse qdrant
    
    echo -e "${YELLOW}Waiting for services to be ready...${NC}"
    sleep 5
    
    # Check NATS
    if curl -s http://localhost:8222/healthz > /dev/null 2>&1; then
        echo -e "${GREEN}✓${NC} NATS ready"
    else
        echo -e "${YELLOW}! NATS starting...${NC}"
    fi
    
    # Check ClickHouse
    if curl -s http://localhost:8123/ping > /dev/null 2>&1; then
        echo -e "${GREEN}✓${NC} ClickHouse ready"
    else
        echo -e "${YELLOW}! ClickHouse starting...${NC}"
    fi
    
    # Check Qdrant
    if curl -s http://localhost:6333/collections > /dev/null 2>&1; then
        echo -e "${GREEN}✓${NC} Qdrant ready"
    else
        echo -e "${YELLOW}! Qdrant starting...${NC}"
    fi
    
    echo ""
}

# Build project
build_project() {
    echo -e "${YELLOW}Building Stratum (this may take a few minutes on first run)...${NC}"
    cargo build --release 2>&1 | while IFS= read -r line; do
        if [[ "$line" == *"Compiling"* ]]; then
            echo -e "  ${CYAN}$line${NC}"
        fi
    done
    echo -e "${GREEN}✓${NC} Build complete"
    echo ""
}

# Show status
show_status() {
    echo -e "${GREEN}${BOLD}╔═══════════════════════════════════════════════════════════╗${NC}"
    echo -e "${GREEN}${BOLD}║              Infrastructure Ready!                        ║${NC}"
    echo -e "${GREEN}${BOLD}╚═══════════════════════════════════════════════════════════╝${NC}"
    echo ""
    echo -e "${CYAN}Infrastructure:${NC}"
    echo -e "  NATS:       http://localhost:4222"
    echo -e "  ClickHouse: http://localhost:8123"
    echo -e "  Qdrant:     http://localhost:6333"
    echo ""
    echo -e "${YELLOW}To start Stratum services, run:${NC} ./dev.sh"
    echo -e "${YELLOW}To stop infrastructure:${NC}         ./stop.sh"
    echo ""
}

# Main
main() {
    check_prereqs
    start_infra
    build_project
    show_status
}

# Run
main

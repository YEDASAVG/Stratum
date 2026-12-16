# LogAI Dashboard Dockerfile
# Next.js with pnpm

# ============================================
# Stage 1: Dependencies
# ============================================
FROM node:22-alpine AS deps

WORKDIR /app

# Install pnpm (pinned to packageManager in package.json)
RUN corepack enable && corepack prepare pnpm@10.8.1 --activate

# Copy package files
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./

# Install dependencies
RUN pnpm install --frozen-lockfile

# ============================================
# Stage 2: Build
# ============================================
FROM node:22-alpine AS builder

WORKDIR /app

# Install pnpm (pinned to packageManager in package.json)
RUN corepack enable && corepack prepare pnpm@10.8.1 --activate

# Copy dependencies from deps stage
COPY --from=deps /app/node_modules ./node_modules
COPY . .

# Nothing host-specific is baked into the image. The browser calls the
# dashboard's own /api routes, and the dashboard server forwards them to
# API_INTERNAL_URL, which is read at runtime.
#
# Optional: build an image whose browser code calls a separate API directly,
# e.g. docker build --build-arg NEXT_PUBLIC_API_URL=https://api.example.com/api
ARG NEXT_PUBLIC_API_URL=
ENV NEXT_PUBLIC_API_URL=${NEXT_PUBLIC_API_URL}

# Build the application
RUN pnpm build

# ============================================
# Stage 3: Runner
# ============================================
FROM node:22-alpine AS runner

# Links the image to the repository on GHCR. The release workflow adds the
# version, revision and creation date on top.
LABEL org.opencontainers.image.source="https://github.com/YEDASAVG/Stratum" \
      org.opencontainers.image.description="Stratum web dashboard" \
      org.opencontainers.image.licenses="Apache-2.0"

WORKDIR /app

ENV NODE_ENV=production
ENV NEXT_TELEMETRY_DISABLED=1

# Create non-root user
RUN addgroup --system --gid 1001 nodejs
RUN adduser --system --uid 1001 nextjs

# Copy built assets
COPY --from=builder /app/public ./public
COPY --from=builder --chown=nextjs:nodejs /app/.next/standalone ./
COPY --from=builder --chown=nextjs:nodejs /app/.next/static ./.next/static

USER nextjs

EXPOSE 3001
ENV PORT=3001
ENV HOSTNAME="0.0.0.0"

CMD ["node", "server.js"]

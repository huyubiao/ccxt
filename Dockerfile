FROM node:22-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /ccxt
COPY package*.json postinstall.js ./
RUN npm ci
COPY build ./build
COPY js ./js
COPY ts ./ts
COPY tsconfig*.json ./
RUN npm run bundle && npm link --ignore-scripts
ENV NODE_PATH=/usr/local/lib/node_modules

# The price pusher and its monitor (docs/pusher.md#deploying). Build from the
# repository root with deploy/build-image.sh: it sends only the files below as
# the context (the repository's target/ is many GB).
#   docker run --env-file pusher.env -v /etc/oil-perps/pusher-key.json:/run/secrets/pusher-key.json:ro \
#     -p 127.0.0.1:9464:9464 oil-perps-pusher                  # the pusher
#   docker run --env-file monitor.env oil-perps-pusher src/monitor.ts   # the monitor
#   docker run --env-file executor.env -v /etc/oil-perps/executor-key.json:/run/secrets/executor-key.json:ro \
#     -e EXECUTOR_KEYPAIR=/run/secrets/executor-key.json oil-perps-pusher src/executor.ts   # the executor
FROM node:22-bookworm-slim
ENV NODE_ENV=production NODE_OPTIONS=--no-warnings
WORKDIR /app
# The feed table and the account parser the deploy scripts and the app use
COPY frontend/package.json frontend/
COPY frontend/src/config/pythFeeds.ts frontend/src/config/
COPY frontend/src/utils/oracleAccount.ts frontend/src/utils/session.ts frontend/src/utils/
COPY backend/pusher/package.json backend/pusher/package-lock.json backend/pusher/tsconfig.json backend/pusher/
# tsx runs the TypeScript directly (it is the runtime here, not a dev tool)
RUN cd backend/pusher && npm ci --ignore-scripts && npm cache clean --force
COPY backend/pusher/src backend/pusher/src
WORKDIR /app/backend/pusher
USER node
ENV PUSHER_KEYPAIR=/run/secrets/pusher-key.json METRICS_HOST=0.0.0.0
EXPOSE 9464 9465 9466
ENTRYPOINT ["node", "--import", "tsx"]
CMD ["src/main.ts"]

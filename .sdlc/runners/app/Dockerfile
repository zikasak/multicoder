FROM rust:bookworm

# System libraries the app needs on Linux, mirroring .github/workflows/ci.yml's
# build-linux job, plus the headless-run tooling: Xvfb (virtual X display),
# mesa-vulkan-drivers (lavapipe software Vulkan, per the README's Linux notes),
# fontconfig + a font package (font-kit needs fonts), git (the worktree layer
# wraps the git CLI) and sqlite3 (handy for test authors inspecting the store).
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential \
      pkg-config \
      libfontconfig-dev \
      libfreetype-dev \
      libsqlite3-dev \
      libwayland-dev \
      libx11-xcb-dev \
      libxkbcommon-dev \
      libxkbcommon-x11-dev \
      libxcb-randr0-dev \
      libxcb-xfixes0-dev \
      fontconfig \
      fonts-dejavu-core \
      xvfb \
      mesa-vulkan-drivers \
      libvulkan1 \
      git \
      sqlite3 \
      ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m tester

WORKDIR /app

# Dependency layer: fetch the locked dependency graph before copying the
# sources, so source edits don't re-fetch crates.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs && cargo fetch --locked

COPY . .
RUN cargo build --release --locked

# /reports is where run-tests.sh writes JUnit XML; make it writable for the
# non-root user the image ends as.
RUN mkdir -p /reports && chown tester /reports

COPY .sdlc/runners/app/run-tests.sh /usr/local/bin/run-tests.sh
RUN chmod +x /usr/local/bin/run-tests.sh

USER tester
ENV HOME=/home/tester

CMD ["/usr/local/bin/run-tests.sh"]

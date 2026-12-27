# The host supplies its driver and a pinned Blender build via a read-only mount.
FROM node:24-trixie-slim
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates ffmpeg imagemagick libsndfile1 fonts-dejavu-core fonts-liberation \
    fonts-noto-color-emoji fonts-noto-core fontconfig chromium chromium-common \
    libgl1 libglx0 libegl1 libgles2 libvulkan1 vulkan-tools libsm6 libxi6 libxrender1 \
    libxkbcommon0 libxfixes3 libxext6 libice6 xauth xvfb libgbm1 \
    python3 python3-venv python3-dev build-essential pkg-config rustc cargo \
    libegl-dev libgl-dev libvulkan-dev libpng-dev libjpeg-dev libsndfile1-dev \
    libavcodec-dev libavformat-dev libavutil-dev libswscale-dev php-cli \
    && rm -rf /var/lib/apt/lists/* && python3 -m venv /opt/python \
    && groupadd -g 65532 render && useradd --no-create-home --uid 65532 --gid 65532 --home /work/home render
ENV PATH="/opt/blender:/opt/python/bin:/opt/runtime/node_modules/.bin:$PATH" \
    HOME=/work/home PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 \
    CHROME=/usr/bin/chromium PLAYWRIGHT_BROWSERS_PATH=/opt/browsers \
    NODE_PATH=/opt/runtime/node_modules XDG_RUNTIME_DIR=/tmp/xdg LANG=C.UTF-8
WORKDIR /opt/runtime
COPY requirements.txt .
RUN pip install --no-cache-dir --only-binary=:all: -r requirements.txt
ARG REMOTION=4.0.551
RUN npm install --ignore-scripts --no-save --no-audit --no-fund \
    "remotion@$REMOTION" "@remotion/cli@$REMOTION" "@remotion/renderer@$REMOTION" \
    "@remotion/bundler@$REMOTION" "@remotion/transitions@$REMOTION" \
    "@remotion/google-fonts@$REMOTION" "@remotion/media-utils@$REMOTION" \
    react@19 react-dom@19 three@0.188.0 playwright@1.66.1 typescript@5 \
    && npm cache clean --force
RUN apt-get update && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/* \
    && cd /usr/share/fonts/truetype \
    && if [ ! -e liberation ] && [ -d liberation2 ]; then ln -s liberation2 liberation; fi
COPY browsers.py chromium-gpu ./
RUN chmod +x chromium-gpu && python3 browsers.py
ENV CHROME=/opt/runtime/chromium-gpu PATH="/usr/local/cuda/bin:$PATH" NVCC=/usr/local/cuda/bin/nvcc \
    LD_LIBRARY_PATH=/usr/local/cuda/lib64 CARGO_NET_OFFLINE=true \
    OMP_NUM_THREADS=2 OPENBLAS_NUM_THREADS=2
COPY runner.py cycles.py checkpoint.py browser.cjs ./
USER 65532:65532
ENTRYPOINT ["/opt/python/bin/python3", "-u", "/opt/runtime/runner.py"]

# syntax=docker/dockerfile:1
ARG BRUSHX_APT_ROUTE=official

FROM ubuntu:latest AS apt-official

# Only the explicitly opted-in hosted amd64 build uses this stage. Keep the
# Ubuntu deb822 suite/components and Signed-By keyring unchanged.
FROM buildpack-deps:26.04-curl AS trusted-certs
FROM apt-official AS apt-azure
COPY --from=trusted-certs /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
RUN test "$(dpkg --print-architecture)" = amd64 && \
    grep -E '^[[:space:]]*URIs:' /etc/apt/sources.list.d/ubuntu.sources && \
    sed -i -E '/^[[:space:]]*URIs:/ { :again; s#(^|[[:space:]]|URIs:)https?://(archive|security)[.]ubuntu[.]com/ubuntu/?([[:space:]]|$)#\1https://azure.archive.ubuntu.com/ubuntu\3#; t again; }' /etc/apt/sources.list.d/ubuntu.sources && \
    apt-get --print-uris update > /tmp/brushx-apt-uris && \
    ! grep -Eq 'https?://(archive|security)[.]ubuntu[.]com/' /tmp/brushx-apt-uris && \
    grep -E 'https://azure[.]archive[.]ubuntu[.]com/ubuntu/dists/[^/[:space:]]+-security/' /tmp/brushx-apt-uris && \
    rm -f /tmp/brushx-apt-uris && \
    printf '%s\n' 'Acquire::Retries "3";' 'Acquire::https::Timeout "10";' 'APT::Update::Error-Mode "any";' > /etc/apt/apt.conf.d/80brush-network && \
    apt-get -o Acquire::https::CaInfo=/etc/ssl/certs/ca-certificates.crt update && \
    apt-get -o Acquire::https::CaInfo=/etc/ssl/certs/ca-certificates.crt install -y --no-install-recommends ca-certificates

FROM apt-${BRUSHX_APT_ROUTE} AS development

ARG USERNAME=devel
ARG USER_UID=1000
ARG USER_GID=$USER_UID

# Install basic utilities and prerequisites.
#   bash-completion - for completion testing
#   bsdmainutils - provides hexdump, used by integration tests
#   neovim - for convenience and modern editing
RUN apt-get update -y && \
    apt-get install -y \
        bash \
        bash-completion \
        bsdmainutils \
        build-essential \
        curl \
        git \
        iputils-ping \
        language-pack-en \
        neovim \
        sed \
        sudo \
        wget

# Install gh cli
# Reference: https://github.com/cli/cli/blob/trunk/docs/install_linux.md
RUN mkdir -p -m 755 /etc/apt/keyrings && \
    wget -qO- https://cli.github.com/packages/githubcli-archive-keyring.gpg | tee /etc/apt/keyrings/githubcli-archive-keyring.gpg > /dev/null && \
    chmod go+r /etc/apt/keyrings/githubcli-archive-keyring.gpg && \
    echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" | sudo tee /etc/apt/sources.list.d/github-cli.list > /dev/null && \
    apt-get update -y && \
    apt-get install -y gh

# Add a non-root user that we'll do our best to use for development.
RUN userdel ubuntu && \
    groupadd --gid $USER_GID $USERNAME && \
    useradd --uid $USER_UID --gid $USER_GID -m $USERNAME && \
    echo "devel ALL=(ALL) NOPASSWD:ALL" >> /etc/sudoers

# Switch to user.
USER devel

# Set up path to include rust components.
ENV PATH="${PATH}:/home/devel/.cargo/bin"

# Copy scripts to temp dir.
WORKDIR /tmp

# Install rust toolchain and cargo tools.
COPY install-rust-tools.sh .
RUN ./install-rust-tools.sh

# Switch back to home dir for normal usage.
WORKDIR /home/devel

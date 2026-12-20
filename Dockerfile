FROM debian:jessie
MAINTAINER Benjamin Kampmann (http://github.com/ligthyear)

RUN apt-get update -y && apt-get upgrade -y \
    && apt-get install -y build-essential sudo g++ pgp python perl make curl git libssl-dev cpulimit \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* /tmp/* /var/tmp/*

RUN curl -sO https://static.rust-lang.org/rustup.sh \
    && bash rustup.sh --yes --channel=nightly \
    && rm -f rustup.sh
ENV LD_LIBRARY_PATH $LD_LIBRARY_PATH:/usr/local/lib

# Setup app
COPY . /app

WORKDIR /app

# workaround for nightly bug: https://github.com/rust-lang/cargo/issues/3344
ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt

# install firejail and build service
RUN etc/install_firejail.sh \
    && cargo build --verbose \
    && rm -rf /tmp/* /var/tmp/*

EXPOSE 5000

CMD ["cargo", "run"]

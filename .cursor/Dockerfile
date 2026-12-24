# The machine Cursor's cloud agents work on. Both images are Debian trixie, so
# PostgreSQL can be copied over and needs no package mirror.
FROM postgres:18-trixie AS postgres
# Libraries PostgreSQL uses that the Rust image lacks or has too old.
RUN mkdir /libraries && cd /lib/x86_64-linux-gnu \
    && cp -L libnuma.so.1 liburing.so.2 libpq.so.5 \
       libLLVM.so.19.1 libz3.so.4 /libraries/

FROM rust:1.97.0-trixie
COPY --from=postgres /libraries/ /usr/local/lib/
COPY --from=postgres /usr/lib/postgresql /usr/lib/postgresql
COPY --from=postgres /usr/share/postgresql /usr/share/postgresql
RUN ldconfig \
    && ! ldd /usr/lib/postgresql/18/bin/* /usr/lib/postgresql/18/lib/llvmjit.so \
        | grep "not found" \
    && rustup component add clippy rustfmt \
    && useradd --create-home --shell /bin/bash ubuntu \
    && chown -R ubuntu /usr/local/cargo /usr/local/rustup
ENV PATH=/usr/lib/postgresql/18/bin:$PATH
ENV EMBRYO_TEST_DB=postgresql://embryo@localhost/postgres
USER ubuntu

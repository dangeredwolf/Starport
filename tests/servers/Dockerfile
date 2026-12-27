FROM debian:trixie-slim
# The FTP servers conflict with each other, so every image has just one.
ARG PACKAGES
RUN apt-get update && apt-get install -y --no-install-recommends openssl $PACKAGES \
 && rm -rf /var/lib/apt/lists/*
RUN useradd -m -s /bin/bash alice && echo 'alice:wonderland' | chpasswd \
 && mkdir -p /run/sshd /var/run/vsftpd/empty /etc/ssl/private /run/proftpd \
 && openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj /CN=starport-test \
      -keyout /etc/ssl/private/server.pem -out /tmp/cert.pem \
 && cat /tmp/cert.pem >> /etc/ssl/private/server.pem \
 && chmod 600 /etc/ssl/private/server.pem \
 && cp /etc/ssl/private/server.pem /etc/ssl/private/pure-ftpd.pem
COPY *.conf *.sh /etc/starport/

# sshd and one Redis in one container. Redis listens on the container's
# loopback only (port 6399, which a host Redis is unlikely to use), so the
# host reaches it through an SSH tunnel or not at all. sshd (port 22) is
# published on the host as 7300.
FROM redis:7-alpine
RUN apk add --no-cache openssh-server
COPY ssh-entrypoint.sh /usr/local/bin/ssh-entrypoint.sh
RUN chmod +x /usr/local/bin/ssh-entrypoint.sh
EXPOSE 22
ENTRYPOINT ["/usr/local/bin/ssh-entrypoint.sh"]

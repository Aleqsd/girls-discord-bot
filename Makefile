.PHONY := install run lint update-service

install:
	python3.11 -m venv .venv
	.venv/bin/pip install -e .

run:
	python -m girls_discord_bot

lint:
	ruff check .

update-service:
	systemctl stop girls-discord-bot
	cd /root/girls-discord-bot && git pull
	/root/girls-discord-bot/.venv/bin/pip install -e /root/girls-discord-bot
	systemctl start girls-discord-bot
	systemctl status girls-discord-bot --no-pager

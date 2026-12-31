from django.core.management.base import BaseCommand

from api import oidc


class Command(BaseCommand):
    help = "清理过期的 OIDC 待登录和已完成登录记录"

    def handle(self, *args, **options):
        deleted = oidc.cleanup_expired()
        self.stdout.write(f"cleaned {deleted} expired OIDC login record(s)")

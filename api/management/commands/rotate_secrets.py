from django.core.cache import cache
from django.core.management.base import BaseCommand, CommandError
from django.db import transaction

from api import secret_store, settings_store
from api.models_pro import AddressBookPeer, OauthProvider, OidcLogin, SystemSetting


class Command(BaseCommand):
    help = "将数据库中的敏感字段重新加密为当前 SECRET_ENCRYPTION_KEY 下的 v2 密文。"

    def add_arguments(self, parser):
        parser.add_argument("--dry-run", action="store_true", help="只检查需要轮换的字段，不写入数据库。")

    def handle(self, *args, **options):
        dry_run = options["dry_run"]
        changed = 0
        targets = (
            (AddressBookPeer, ("password",), None),
            (OauthProvider, ("client_secret",), None),
            (OidcLogin, ("access_token",), None),
            (SystemSetting, ("value",), {"key__in": sorted(settings_store.SENSITIVE_KEYS)}),
        )
        try:
            with transaction.atomic():
                for model, fields, filters in targets:
                    queryset = model.objects.filter(**(filters or {})).only("pk", *fields)
                    for row in queryset.iterator():
                        update_fields = []
                        for field in fields:
                            value = getattr(row, field)
                            if not secret_store.needs_rotation(value):
                                continue
                            changed += 1
                            if dry_run:
                                continue
                            setattr(row, field, secret_store.rotate_secret(value))
                            update_fields.append(field)
                        if update_fields:
                            row.save(update_fields=update_fields)
                        if not dry_run and model is SystemSetting:
                            cache.delete(settings_store.CACHE_PREFIX + row.key)
        except secret_store.SecretStoreError as exc:
            raise CommandError("敏感字段轮换失败（未写入任何改动）：%s" % exc) from exc

        if dry_run:
            self.stdout.write("需要轮换的字段数：%d（dry-run，未写入）" % changed)
        else:
            self.stdout.write("已轮换的字段数：%d" % changed)

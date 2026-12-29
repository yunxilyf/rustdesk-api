from django.core.management import call_command
from django.db import migrations, models
from django.db.models import F

from api import secret_store


def encrypt_shared_passwords(apps, schema_editor):
    AddressBookPeer = apps.get_model("api", "AddressBookPeer")
    for peer in AddressBookPeer.objects.filter(ab__is_personal=False).exclude(password="").iterator():
        if not secret_store.is_encrypted(peer.password):
            peer.password = secret_store.encrypt_secret(peer.password)
            peer.save(update_fields=["password"])


def expire_null_tokens(apps, schema_editor):
    # 历史 NULL 过期令牌一律失效，用户重新登录后签发带明确过期时间的新令牌。
    RustDeskToken = apps.get_model("api", "RustDeskToken")
    RustDeskToken.objects.filter(expires_at__isnull=True).update(expires_at=F("create_time"))


def create_cache_table(apps, schema_editor):
    call_command("createcachetable", "rustdesk_cache", verbosity=0)


class Migration(migrations.Migration):
    dependencies = [("api", "0025_security_hardening")]

    operations = [
        migrations.CreateModel(
            name="AddressBookMember",
            fields=[
                ("id", models.AutoField(auto_created=True, primary_key=True, serialize=False, verbose_name="ID")),
                ("permission", models.SmallIntegerField(choices=[(1, "只读"), (2, "读写联系人"), (3, "完全控制")], default=1, verbose_name="权限")),
                ("created_at", models.DateTimeField(auto_now_add=True)),
                ("ab", models.ForeignKey(on_delete=models.deletion.CASCADE, related_name="members", to="api.addressbook")),
                (
                    "user",
                    models.ForeignKey(
                        on_delete=models.deletion.CASCADE,
                        related_name="address_book_memberships",
                        to="api.userprofile",
                        verbose_name="成员",
                    ),
                ),
            ],
            options={
                "verbose_name": "地址簿成员",
                "verbose_name_plural": "地址簿成员列表",
                "ordering": ["id"],
                "unique_together": {("ab", "user")},
            },
        ),
        migrations.AlterField(
            model_name="addressbookpeer",
            name="password",
            field=models.CharField(blank=True, default="", max_length=512, verbose_name="密码"),
        ),
        migrations.RunPython(encrypt_shared_passwords, migrations.RunPython.noop),
        migrations.RunPython(expire_null_tokens, migrations.RunPython.noop),
        migrations.RunPython(create_cache_table, migrations.RunPython.noop),
    ]

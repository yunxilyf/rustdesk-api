import hashlib

from django.db import migrations, models


def hash_existing_tokens(apps, schema_editor):
    """旧明文令牌只保留 SHA-256 哈希，随后清空旧列；明文由客户端重新登录获得。"""
    RustDeskToken = apps.get_model("api", "RustDeskToken")
    for row in RustDeskToken.objects.exclude(access_token="").iterator():
        value = (row.access_token or "").strip()
        if not value:
            row.access_token = ""
            row.save(update_fields=["access_token"])
            continue
        row.token_hash = hashlib.sha256(value.encode("utf-8")).hexdigest()
        row.access_token = ""
        row.save(update_fields=["token_hash", "access_token"])


class Migration(migrations.Migration):
    dependencies = [("api", "0027_encrypt_cli_shared_passwords")]

    operations = [
        migrations.AddField(
            model_name="rustdesktoken",
            name="token_hash",
            field=models.CharField(
                blank=True, db_index=True, default="", max_length=64, verbose_name="令牌哈希"
            ),
        ),
        migrations.RunPython(hash_existing_tokens, migrations.RunPython.noop),
    ]

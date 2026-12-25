from django.db import migrations, models

from api import secret_store


def encrypt_existing_secrets(apps, schema_editor):
    """把旧版本明文保存的第三方登录密钥与临时令牌转换为密文。"""
    OauthProvider = apps.get_model("api", "OauthProvider")
    for row in OauthProvider.objects.exclude(client_secret="").iterator():
        if not secret_store.is_encrypted(row.client_secret):
            row.client_secret = secret_store.encrypt_secret(row.client_secret)
            row.save(update_fields=["client_secret"])
    SystemSetting = apps.get_model("api", "SystemSetting")
    for row in SystemSetting.objects.filter(key="oidc_client_secret").exclude(value="").iterator():
        if not secret_store.is_encrypted(row.value):
            row.value = secret_store.encrypt_secret(row.value)
            row.save(update_fields=["value"])
    OidcLogin = apps.get_model("api", "OidcLogin")
    for row in OidcLogin.objects.exclude(access_token="").iterator():
        if not secret_store.is_encrypted(row.access_token):
            row.access_token = secret_store.encrypt_secret(row.access_token)
            row.save(update_fields=["access_token"])


class Migration(migrations.Migration):
    dependencies = [
        ("api", "0022_oidclogin_flow"),
    ]

    operations = [
        migrations.AlterField(
            model_name="oauthprovider",
            name="client_secret",
            field=models.CharField(blank=True, default="", max_length=512, verbose_name="客户端密钥"),
        ),
        migrations.AlterField(
            model_name="oidclogin",
            name="access_token",
            field=models.CharField(blank=True, default="", max_length=255, verbose_name="访问令牌"),
        ),
        migrations.AlterField(
            model_name="systemsetting",
            name="value",
            field=models.CharField(blank=True, default="", max_length=1024, verbose_name="值"),
        ),
        migrations.RunPython(encrypt_existing_secrets, migrations.RunPython.noop),
    ]

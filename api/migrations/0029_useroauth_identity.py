from django.conf import settings
from django.db import migrations, models


def populate_identity(apps, schema_editor):
    """给旧绑定补齐 issuer/oauth_type，避免不同 IdP 的相同 sub 串号。"""
    UserOauth = apps.get_model("api", "UserOauth")
    OauthProvider = apps.get_model("api", "OauthProvider")
    SystemSetting = apps.get_model("api", "SystemSetting")
    providers = {row.op: row for row in OauthProvider.objects.all()}
    runtime = {
        row.key: (row.value or "").strip()
        for row in SystemSetting.objects.filter(
            key__in=("oidc_issuer", "oidc_label")
        )
    }
    legacy_issuer = (runtime.get("oidc_issuer") or getattr(settings, "OIDC_ISSUER", "") or "").strip().rstrip("/")[:255]
    legacy_label = (
        runtime.get("oidc_label") or getattr(settings, "OIDC_BUTTON_LABEL", "") or "OIDC"
    ).strip()[:32]
    for link in UserOauth.objects.all().iterator():
        provider = providers.get(link.op)
        if provider is not None:
            oauth_type = (provider.oauth_type or "").strip().lower()[:16]
            issuer = (provider.issuer or "").strip().rstrip("/")[:255]
            if not issuer and oauth_type == "google":
                issuer = "https://accounts.google.com"
        elif link.op == legacy_label:
            oauth_type = "oidc"
            issuer = legacy_issuer
        else:
            oauth_type = ""
            issuer = ""
        if link.oauth_type != oauth_type or link.issuer != issuer:
            link.oauth_type = oauth_type
            link.issuer = issuer
            link.save(update_fields=["oauth_type", "issuer"])


class Migration(migrations.Migration):
    dependencies = [("api", "0028_rustdesktoken_hash")]

    operations = [
        migrations.AddField(
            model_name="useroauth",
            name="issuer",
            field=models.CharField(blank=True, db_index=True, default="", max_length=255, verbose_name="签发方"),
        ),
        migrations.AddField(
            model_name="useroauth",
            name="oauth_type",
            field=models.CharField(blank=True, db_index=True, default="", max_length=16, verbose_name="登录类型"),
        ),
        migrations.RunPython(populate_identity, migrations.RunPython.noop),
        migrations.RemoveConstraint(
            model_name="useroauth",
            name="uniq_user_oauth_op_openid",
        ),
        migrations.AddConstraint(
            model_name="useroauth",
            constraint=models.UniqueConstraint(
                fields=("op", "oauth_type", "issuer", "openid"),
                name="uniq_user_oauth_identity",
            ),
        ),
    ]

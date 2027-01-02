# Generated manually: 设备按 rid 取最新一条的复合索引（与 rust/schema_v1.sql 同步）

from django.db import migrations, models


class Migration(migrations.Migration):

    dependencies = [
        ('api', '0031_oidc_login_claim'),
    ]

    operations = [
        migrations.AddIndex(
            model_name='rustdesdevice',
            index=models.Index(fields=['rid', 'update_time', 'id'], name='idx_device_rid_update_time'),
        ),
    ]

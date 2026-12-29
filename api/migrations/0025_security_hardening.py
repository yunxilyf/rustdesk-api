from django.db import migrations, models


def clear_shared_rhash(apps, schema_editor):
    AddressBookPeer = apps.get_model("api", "AddressBookPeer")
    AddressBookPeer.objects.filter(ab__is_personal=False).exclude(rhash="").update(rhash="")


def dedupe_peers(apps, schema_editor):
    RustDeskPeer = apps.get_model("api", "RustDeskPeer")
    seen = set()
    for peer in RustDeskPeer.objects.order_by("id").iterator():
        if peer.rid in seen:
            peer.delete()
        else:
            seen.add(peer.rid)


class Migration(migrations.Migration):
    dependencies = [("api", "0024_group_guid_backfill")]

    operations = [
        migrations.RunPython(clear_shared_rhash, migrations.RunPython.noop),
        migrations.RunPython(dedupe_peers, migrations.RunPython.noop),
        migrations.AlterField(
            model_name="rustdeskpeer",
            name="rid",
            field=models.CharField(max_length=60, unique=True, verbose_name="客户端ID"),
        ),
        migrations.AddField(
            model_name="oidclogin",
            name="initiator_ip",
            field=models.CharField(blank=True, default="", max_length=64, verbose_name="发起端 IP"),
        ),
    ]

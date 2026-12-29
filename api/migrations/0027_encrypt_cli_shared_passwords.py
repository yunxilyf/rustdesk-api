from django.db import migrations

from api import secret_store


def encrypt_remaining_shared_passwords(apps, schema_editor):
    """补齐共享地址簿遗留明文密码，并清理个人簿不再使用的明文密码。"""
    AddressBookPeer = apps.get_model("api", "AddressBookPeer")
    for peer in AddressBookPeer.objects.filter(ab__is_personal=False).exclude(password="").iterator():
        if not secret_store.is_encrypted(peer.password):
            peer.password = secret_store.encrypt_secret(peer.password)
            peer.save(update_fields=["password"])
    for peer in AddressBookPeer.objects.filter(ab__is_personal=True).exclude(password="").iterator():
        if not secret_store.is_encrypted(peer.password):
            peer.password = ""
            peer.save(update_fields=["password"])


class Migration(migrations.Migration):
    dependencies = [("api", "0026_addressbook_members_and_token_expiry")]

    operations = [
        migrations.RunPython(encrypt_remaining_shared_passwords, migrations.RunPython.noop),
    ]

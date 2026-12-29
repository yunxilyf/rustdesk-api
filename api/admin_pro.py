"""新版客户端接口（1.5.x）相关模型的后台管理注册。

旧版模型（RustDeskToken/Tag/Peer/RustDesDevice/ConnLog/FileLog）仍由
api/admin_user.py 注册；这里只补充多地址簿、设备分组、录像与切换授权。
"""

from django.contrib import admin
from django.utils.translation import gettext as _

from api.models_pro import (
    AddressBook,
    AddressBookPeer,
    AddressBookTag,
    DeviceGroup,
    DeviceGroupPeer,
    DeviceRecord,
    OauthProvider,
    SwitchGrant,
    SystemSetting,
    UserOauth,
)


class AddressBookTagInline(admin.TabularInline):
    model = AddressBookTag
    extra = 1
    fields = ("name", "color")


class AddressBookPeerInline(admin.TabularInline):
    model = AddressBookPeer
    extra = 1
    fields = ("rid", "alias", "username", "hostname", "platform", "tags", "note")


class AddressBookAdmin(admin.ModelAdmin):
    list_display = ("guid", "name", "owner", "rule", "is_personal", "peer_count", "updated_at")
    list_filter = ("is_personal", "rule")
    search_fields = ("guid", "name", "owner__username")
    readonly_fields = ("guid", "created_at", "updated_at")
    inlines = (AddressBookTagInline, AddressBookPeerInline)
    fieldsets = (
        (_("基本信息"), {"fields": ("guid", "name", "owner", "note", "rule", "is_personal")}),
        (_("扩展"), {"fields": ("info", "created_at", "updated_at")}),
    )

    @admin.display(description=_("联系人"))
    def peer_count(self, obj):
        return obj.peers.count()


class DeviceGroupPeerInline(admin.TabularInline):
    model = DeviceGroupPeer
    extra = 1
    fields = ("rid",)


class DeviceGroupAdmin(admin.ModelAdmin):
    list_display = ("guid", "name", "owner", "member_count", "updated_at")
    search_fields = ("guid", "name", "owner__username")
    readonly_fields = ("guid", "created_at", "updated_at")
    inlines = (DeviceGroupPeerInline,)

    @admin.display(description=_("设备数"))
    def member_count(self, obj):
        return obj.members.count()


class DeviceRecordAdmin(admin.ModelAdmin):
    list_display = ("rid", "peer_id", "file", "size", "created_at")
    search_fields = ("rid", "peer_id", "file")
    list_filter = ("created_at",)
    readonly_fields = ("created_at",)


class SwitchGrantAdmin(admin.ModelAdmin):
    list_display = ("rid", "accepted", "created_at")
    search_fields = ("rid", "verifier")
    list_filter = ("accepted",)
    readonly_fields = ("created_at",)


admin.site.register(AddressBook, AddressBookAdmin)
admin.site.register(DeviceGroup, DeviceGroupAdmin)
admin.site.register(DeviceRecord, DeviceRecordAdmin)
admin.site.register(SwitchGrant, SwitchGrantAdmin)
admin.site.register(AddressBookTag)


@admin.register(AddressBookPeer)
class AddressBookPeerAdmin(admin.ModelAdmin):
    list_display = ("rid", "ab", "alias", "hostname", "has_password")
    search_fields = ("rid", "alias", "hostname", "ab__name")
    exclude = ("password",)

    @admin.display(boolean=True, description="已设置密码")
    def has_password(self, obj):
        return bool(obj.password)


admin.site.register(DeviceGroupPeer)


@admin.register(SystemSetting)
class SystemSettingAdmin(admin.ModelAdmin):
    list_display = ("key", "value", "updated_at")
    search_fields = ("key",)


@admin.register(OauthProvider)
class OauthProviderAdmin(admin.ModelAdmin):
    """第三方登录配置。日常改配置走控制台，这里用于排障与批量修正。"""

    list_display = ("op", "name", "oauth_type", "enabled", "sort", "updated_at")
    list_filter = ("oauth_type", "enabled")
    search_fields = ("op", "name", "client_id")
    ordering = ("sort", "id")
    # 密钥不进入 admin 表单/页面，避免被浏览器渲染成明文；修改密钥统一走控制台。
    exclude = ("client_secret",)


@admin.register(UserOauth)
class UserOauthAdmin(admin.ModelAdmin):
    """第三方身份与本地账号的绑定关系；换绑需先删这里的记录。"""

    list_display = ("user", "op", "openid", "created_at")
    list_filter = ("op",)
    search_fields = ("openid", "user__username")
    raw_id_fields = ("user",)
    ordering = ("-id",)

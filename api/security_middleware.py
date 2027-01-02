"""跨请求的安全中间件。"""

from django.http import HttpResponse

from api import throttle


class TrustedProxyProtoMiddleware:
    """只在直连对端属于可信代理网段时保留 X-Forwarded-Proto。

    后端端口若被绕过反向代理直连，客户端伪造 X-Forwarded-Proto: https 就能让
    request.is_secure() 变真，从而跳过 SECURE_SSL_REDIRECT 并触发 HSTS。
    必须排在 SecurityMiddleware 之前（SSL 跳转读的就是 request.is_secure()）。
    """

    def __init__(self, get_response):
        self.get_response = get_response

    def __call__(self, request):
        if "HTTP_X_FORWARDED_PROTO" in request.META and not throttle.is_trusted_proxy(
            request.META.get("REMOTE_ADDR", "")
        ):
            request.META.pop("HTTP_X_FORWARDED_PROTO", None)
        return self.get_response(request)


class AdminLoginThrottleMiddleware:
    """给 Django Admin 登录加上与客户端/控制台一致的失败节流。

    放在 AuthenticationMiddleware 之后，成功后可以直接读取 request.user。
    只拦截 POST /admin/login/；GET 登录页不受影响。
    """

    def __init__(self, get_response):
        self.get_response = get_response

    def __call__(self, request):
        is_admin_login = request.path.rstrip("/") == "/admin/login"
        if not is_admin_login or request.method != "POST":
            return self.get_response(request)

        username = request.POST.get("username", "")
        if throttle.blocked("admin", request, username) or throttle.ip_blocked("admin", request):
            return HttpResponse("登录尝试次数过多，请稍后再试。", status=429, content_type="text/plain; charset=utf-8")

        response = self.get_response(request)
        if request.user.is_authenticated and response.status_code in (302, 303):
            throttle.reset("admin", request, username)
        elif response.status_code == 200:
            throttle.fail("admin", request, username)
            throttle.ip_fail("admin", request)
        return response
